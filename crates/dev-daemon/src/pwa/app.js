(() => {
  'use strict';

  const state = {
    ws: null,
    nextId: 1,
    pending: new Map(),
    reconnectTimer: null,
    agents: [],
    roots: [],
    workspaces: [],
    activeRoot: null,
    activeSession: 'main',
    sessions: [],
    sessionInfo: null,
    events: [],
    toolMap: new Map(),
    eventNodes: [],
    toolNodes: new Map(),
    dirtyFull: false,
    dirtyLast: false,
    dirtyTools: new Set(),
    permissions: new Map(), // key `${root}::${session}::${id}` -> perm
    heldMessages: [],
    reviewFiles: [],
    selectedReviewTree: null,
    selectedReviewFile: null,
    selectedReviewContent: null,
    atBottom: true,
    unseenOutput: false,
    rafScheduled: false,
  };

  const $ = (id) => document.getElementById(id);

  // Workspaces of the daemon's peers: a root of host NAME is spelled dev://NAME/path, and the
  // daemon relays what is asked of it. Only `root` comes back spelled so: other paths are
  // the peer's own.
  const peer = { defaults: new Map(), roots: {}, workspaces: {}, hosts: [] };
  let localRoots = [];
  let localWorkspaces = [];

  function hostOf(root) {
    const m = /^dev:\/\/([^/]+)\//.exec(root || '');
    return m ? m[1] : null;
  }

  function qualify(host, path) {
    return host && path && !path.startsWith('dev://') ? `dev://${host}${path}` : path;
  }

  function mergeLists() {
    state.roots = localRoots.concat(...Object.values(peer.roots));
    state.workspaces = localWorkspaces.concat(...Object.values(peer.workspaces));
  }

  async function loadPeers() {
    const res = await rpc('dev/peers').catch(() => ({ peers: [] }));
    const hosts = (res.peers || []).filter((p) => p.state === 'connected').map((p) => p.name);
    peer.hosts = hosts;
    peer.roots = {};
    peer.workspaces = {};
    await Promise.all(hosts.map(async (host) => {
      const [watch, ws, agents] = await Promise.all([
        rpc('dev/watch', { host }).catch(() => ({ roots: [] })),
        rpc('dev/workspaces', { host }).catch(() => ({ workspaces: [] })),
        rpc('dev/agents', { host }).catch(() => ({})),
      ]);
      peer.defaults.set(host, agents.default);
      peer.roots[host] = watch.roots || [];
      peer.workspaces[host] = (ws.workspaces || []).map((w) => ({ ...w, home: qualify(host, w.home) }));
    }));
    mergeLists();
  }

  function sessionAgent(root, info) {
    const host = hostOf(root);
    return info?.agent || (host ? peer.defaults.get(host) : state.defaultAgent) || '';
  }

  function labelOf(root, label) {
    const host = hostOf(root);
    return host ? `${host} · ${label}` : label;
  }

  function draftKey(root, session) {
    return `dev:draft:${root || ''}:${session || 'main'}`;
  }

  function saveDraft(text, root = state.activeRoot, session = state.activeSession) {
    if (!root) return;
    try {
      const key = draftKey(root, session);
      if (text) localStorage.setItem(key, text);
      else localStorage.removeItem(key);
    } catch (_) {}
  }

  function loadDraft(root = state.activeRoot, session = state.activeSession) {
    if (!root) return '';
    try {
      return localStorage.getItem(draftKey(root, session)) || '';
    } catch (_) {
      return '';
    }
  }

  function parseHashParams() {
    const raw = (location.hash || '').replace(/^#/, '');
    const out = {};
    for (const part of raw.split('&')) {
      if (!part) continue;
      const eq = part.indexOf('=');
      if (eq === -1) continue;
      const k = decodeURIComponent(part.slice(0, eq));
      const v = decodeURIComponent(part.slice(eq + 1));
      out[k] = v;
    }
    return out;
  }

  function scrubTokenFromHash(params) {
    delete params.t;
    delete params.token;
    const pairs = Object.entries(params).map(
      ([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(v)}`
    );
    const clean = pairs.length ? `#${pairs.join('&')}` : location.pathname + location.search;
    history.replaceState(null, '', clean);
  }

  function showToast(msg, ms = 4500) {
    if (msg === 'connection lost' || msg === 'not connected to dev-daemon') return;
    const bar = $('toast-bar');
    bar.textContent = msg;
    bar.classList.remove('hidden');
    clearTimeout(showToast._t);
    showToast._t = setTimeout(() => bar.classList.add('hidden'), ms);
  }

  async function postJson(path, body) {
    const res = await fetch(path, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    });
    const data = await res.json().catch(() => ({}));
    return { ok: res.ok, status: res.status, data };
  }

  // Report gestures, never the keys or text. Automatic scrolling and reconnects are idle.
  let lastGesture = -Infinity;
  function interaction(event) {
    if (!event.isTrusted || state.ws?.readyState !== WebSocket.OPEN) return;
    const now = performance.now();
    if (now - lastGesture < 5000) return;
    lastGesture = now;
    const host = hostOf(state.activeRoot);
    rpc('dev/interaction', host ? { host } : {}).catch(() => {});
  }
  for (const type of ['pointerdown', 'keydown', 'input', 'wheel', 'touchmove']) {
    document.addEventListener(type, interaction, { capture: true, passive: true });
  }

  function rpc(method, params = {}) {
    return new Promise((resolve, reject) => {
      if (!state.ws || state.ws.readyState !== WebSocket.OPEN) {
        return reject(new Error('not connected to dev-daemon'));
      }
      const id = state.nextId++;
      state.pending.set(id, { resolve, reject });
      state.ws.send(JSON.stringify({ jsonrpc: '2.0', id, method, params }));
    });
  }

  function setConnStatus(kind, label) {
    const button = $('conn-status');
    button.className = `conn-${kind}`;
    button.setAttribute('aria-label', `Connection status: ${label}`);
    $('conn-details').textContent = label;
    if (kind !== 'ok') setAgentStatus(kind === 'off' ? 'Offline' : 'Connecting…');
    else if (!state.activeRoot) setAgentStatus('Idle', 'idle');
  }

  async function boot() {
    if ('serviceWorker' in navigator) {
      navigator.serviceWorker.register('/sw.js').catch(() => {});
    }
    const hash = parseHashParams();
    if (hash.root) state.activeRoot = hash.root;
    if (hash.session) state.activeSession = hash.session;

    const urlToken = hash.t || hash.token;
    if (urlToken) {
      const r = await postJson('/api/auth', { token: urlToken });
      if (r.ok) {
        scrubTokenFromHash(hash);
        enterApp();
        return;
      }
    }

    const check = await fetch('/api/session').catch(() => null);
    if (check && check.ok) {
      enterApp();
    } else {
      showAuthScreen();
    }
  }

  function showAuthScreen(errText) {
    $('app').classList.add('hidden');
    $('auth-screen').classList.remove('hidden');
    const err = $('auth-error');
    if (errText) {
      err.textContent = errText;
      err.classList.remove('hidden');
    } else {
      err.classList.add('hidden');
    }
  }

  function enterApp() {
    $('auth-screen').classList.add('hidden');
    $('app').classList.remove('hidden');
    stir(false);
    connectWs();
  }

  function connectWs() {
    clearTimeout(state.reconnectTimer);
    if (state.ws) {
      try { state.ws.close(); } catch (_) {}
    }
    setConnStatus('connecting', state.ws ? 'Reconnecting to daemon…' : 'Connecting to daemon…');
    const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
    const ws = new WebSocket(`${proto}//${location.host}/ws`);
    state.ws = ws;

    ws.onopen = async () => {
      setConnStatus('connecting', 'Connected. Syncing…');
      try {
        // A daemon of another build serves another page than this one: load it. What was
        // typed is kept as a draft.
        const build = await rpc('dev/version').then((v) => v.commit).catch(() => null);
        if (build && state.build && build !== state.build) return location.reload();
        state.build = build || state.build;
        if (ws.readyState !== WebSocket.OPEN) return;
        const [agentsRes, watchRes, wsRes] = await Promise.all([
          rpc('dev/agents'),
          rpc('dev/watch'),
          rpc('dev/workspaces').catch(() => ({ workspaces: [] })),
        ]);
        setConnStatus('ok', 'Live · Connected to daemon');
        state.agents = agentsRes.agents || [];
        state.defaultAgent = agentsRes.default;
        localRoots = watchRes.roots || [];
        localWorkspaces = wsRes.workspaces || [];
        mergeLists();
        await loadPeers();
        // A connection made again finds the shell as it was.
        if (!state.activeRoot && !$('tab-shell').classList.contains('hidden')) showShell();
        renderAgentSelect();
        renderWorkspaces();

        if (!state.activeRoot) {
          const first =
            (state.roots[0] && state.roots[0].root) ||
            (state.workspaces[0] && state.workspaces[0].home);
          if (first) state.activeRoot = first;
        }
        if (state.activeRoot) {
          await subscribeCurrent();
        } else refreshHippo();
      } catch (e) {
        if (ws.readyState === WebSocket.OPEN) setConnStatus('connecting', `Sync failed · ${e.message}`);
      }
    };

    ws.onmessage = (ev) => {
      let msg;
      try { msg = JSON.parse(ev.data); } catch (_) { return; }
      if (msg.id !== undefined && (msg.result !== undefined || msg.error !== undefined)) {
        const waiter = state.pending.get(msg.id);
        if (waiter) {
          state.pending.delete(msg.id);
          if (msg.error) waiter.reject(new Error(msg.error.message || 'RPC error'));
          else waiter.resolve(msg.result);
        }
        return;
      }
      if (msg.method) {
        handleNotification(msg.method, msg.params || {});
      }
    };

    ws.onclose = async () => {
      if (shell.view?.running) shell.view.stop('Disconnected');
      setConnStatus('off', 'Connection lost · Retrying automatically');
      refreshHippo();
      for (const [, waiter] of state.pending) {
        waiter.reject(new Error('connection lost'));
      }
      state.pending.clear();
      const check = await fetch('/api/session').catch(() => null);
      if (check && check.status === 401) {
        showAuthScreen('Session expired or token rotated.');
        return;
      }
      state.reconnectTimer = setTimeout(connectWs, 2000);
    };
  }

  function handleNotification(method, params) {
    if (method === 'dev/peers/changed' || method === 'dev/peer/lost') {
      loadPeers().then(renderWorkspaces);
      return;
    }
    if (method === 'dev/roots') {
      if (params.host) peer.roots[params.host] = params.roots || [];
      else localRoots = params.roots || [];
      mergeLists();
      const root = (params.roots || []).find(r => r.root === state.activeRoot);
      const active = root?.sessions?.find(s => s.name === state.activeSession)
        || (state.activeSession === 'main' ? root : null);
      if (active) {
        state.sessionInfo ??= {};
        state.sessionInfo.state = active.state === 'waiting' ? 'working' : active.state;
        state.sessionInfo.waiting = active.asked != null || active.state === 'waiting';
      }
      renderWorkspaces();
      renderHeader();
      renderAttention();
      updateReviewBadge();
      return;
    }
    if (method === 'dev/workspaces/changed') {
      const before = JSON.stringify(workspacePrs());
      reloadWorkspaces().then(() => prsChanged(before));
      return;
    }
    if (method === 'dev/sessions/changed') {
      if (params.root === state.activeRoot) {
        state.sessions = params.sessions || [];
        renderSessions();
        refreshHeldMessages();
      }
      return;
    }
    if (method === 'dev/questionDone') {
      closeQuestion(params);
      return;
    }
    if (method === 'dev/permission') {
      const key = `${params.root}::${params.session || 'main'}::${params.id}`;
      state.permissions.set(key, params);
      if (params.root === state.activeRoot && (params.session || 'main') === state.activeSession) {
        state.sessionInfo ??= {};
        state.sessionInfo.waiting = true;
        renderHeader();
      }
      renderAttention();
      renderWorkspaces();
      return;
    }
    if (method === 'dev/shell/output' || method === 'dev/shell/exit') {
      if ((params.host || '') !== shell.host || (params.workspace || '') !== shellParams().workspace) return;
      if (method === 'dev/shell/exit') {
        shell.ended = true;
        shell.view?.stop('Shell ended');
      } else shell.view?.write(params.data || '');
      return;
    }
    if (method === 'dev/update') {
      if (params.root === state.activeRoot && (params.session || 'main') === state.activeSession) {
        applyLiveUpdate({ ...params.update, seq: params.seq });
      } else if (params.update) {
        acknowledge(params.update);
      }
    }
  }

  // Keep the pair per browser tab, including across a daemon reload.
  let recent = [];
  try {
    recent = JSON.parse(sessionStorage.getItem('dev:recent') || '[]').filter(s => s?.root && s.session);
  } catch (_) {}

  function saveRecent(pair) {
    recent = pair;
    try { sessionStorage.setItem('dev:recent', JSON.stringify(pair)); } catch (_) {}
  }

  function renderPrevious(items) {
    // A different client can clear shared unread. Remember turns missed in this tab.
    let changed = false;
    for (const entry of recent) {
      const row = items.find(s => s.root === entry.root && s.session === entry.session);
      if (!row) continue;
      const active = entry.root === state.activeRoot && entry.session === state.activeSession;
      const seen = active && document.visibilityState === 'visible' && !$('tab-chat').classList.contains('hidden');
      const missed = !seen && !!(entry.missed || (entry.ended != null && row.ended > entry.ended)
        || (row.unread && !entry.unread));
      if (entry.ended !== row.ended || entry.unread !== !!row.unread || entry.missed !== missed) {
        Object.assign(entry, { ended: row.ended, unread: !!row.unread, missed });
        changed = true;
      }
    }
    if (changed) saveRecent(recent);
    const button = $('previous-session');
    const previous = recent.find(s => s.root !== state.activeRoot || s.session !== state.activeSession);
    button.classList.toggle('hidden', !previous);
    if (!previous) return;
    const { root, session } = previous;
    const item = items.find(s => s.root === root && s.session === session);
    const label = item?.label || labelOf(root, basename(root) + ' / ' + session);
    button.classList.toggle('waiting', item?.rank === 0);
    button.classList.toggle('unread', !!previous.missed);
    button.title = 'Switch to ' + label + (item?.rank === 0 ? ' · Needs you' : '') + (previous.missed ? ' · Unread' : '');
    button.setAttribute('aria-label', button.title);
    button.onclick = () => {
      switchTab('chat');
      openSession(root, session);
    };
  }

  function openSession(root, session) {
    state.activeRoot = root;
    state.activeSession = session;
    closeMobileSidebar();
    subscribeCurrent();
  }

  let subscription;
  async function subscribeCurrent() {
    const root = state.activeRoot;
    const session = state.activeSession;
    if (!root) return;
    const changed = subscription?.root !== root || subscription.session !== session;
    const request = { root, session };
    if (hostOf(subscription?.root) !== hostOf(root)) renderHippo(null);
    subscription = request;
    if (!$('tab-shell').classList.contains('hidden')) showShell();
    refreshHippo();
    if (changed) {
      state.sessionInfo = null;
      ingestReplay([]);
      renderWorkspaces();
      renderHeader();
    }
    setAgentStatus('Syncing…');
    clearSuggestion();
    promptBox.value = loadDraft();
    renderImages();
    fitPrompt();
    try {
      const res = await rpc('dev/subscribe', { root, session });
      if (request !== subscription) return;
      let sessions = res.sessions?.sessions || res.sessions || [];
      if (!Array.isArray(sessions)) {
        const listed = await rpc('dev/session/list', { root }).catch(() => ({ sessions: [] }));
        if (request !== subscription) return;
        sessions = listed.sessions || [];
      }
      state.sessionInfo = { ...res.session, waiting: !!res.permissions?.length };
      state.sessions = sessions;
      if (recent[0]?.root !== root || recent[0]?.session !== session) {
        saveRecent([{ root, session }, ...recent.slice(0, 1)]);
        renderPrevious(boardItems());
      }
      // Sync permissions for this session
      for (const [k, p] of state.permissions) {
        if (p.root === state.activeRoot && (p.session || 'main') === state.activeSession) {
          if (p.dialog && res.permissions?.some(q => q.id === p.id && q.title === p.title &&
              JSON.stringify(q.form) === JSON.stringify(p.form))) continue;
          p.dialog?.remove();
          state.permissions.delete(k);
        }
      }
      for (const p of res.permissions || []) {
        const key = `${p.root || state.activeRoot}::${p.session || state.activeSession}::${p.id}`;
        if (!state.permissions.has(key)) state.permissions.set(key, p);
      }

      ingestReplay(res.events || []);
      renderSessions();
      renderHeader();
      renderConfigSelectors();
      renderAttention();
      updateReviewBadge();
      refreshHeldMessages();
      markSeen();
      history.replaceState(
        null,
        '',
        `#root=${encodeURIComponent(state.activeRoot)}&session=${encodeURIComponent(state.activeSession)}`
      );
    } catch (e) {
      if (request !== subscription) return;
      if (state.ws?.readyState === WebSocket.OPEN) setAgentStatus('Unavailable');
      showToast(e.message);
    }
  }

  async function refreshHeldMessages() {
    if (!state.activeRoot) return;
    try {
      const res = await rpc('dev/session/messages', {
        root: state.activeRoot,
        session: state.activeSession,
      });
      state.heldMessages = res.held || [];
      renderAttention();
    } catch (_) {}
  }

  function basename(p) {
    if (!p) return '';
    const parts = p.replace(/\/+$/, '').split('/');
    return parts[parts.length - 1] || p;
  }

  // The board: every session of every host, those that need the user first (the longest wait
  // on top), then those at work, those whose last turn nobody saw, then the rest, the latest
  // first. A workspace nobody prompted yet is one line, its main session.
  function boardItems() {
    const items = [];
    const listed = new Set();
    const asking = new Set();
    for (const p of state.permissions.values()) asking.add(`${p.root}::${p.session || 'main'}`);
    for (const r of state.roots) {
      listed.add(r.root);
      const ws = state.workspaces.find((w) => w.home === r.root);
      const label = labelOf(r.root, r.workspace || (ws && ws.name) || basename(r.root));
      const sessions = Array.isArray(r.sessions) && r.sessions.length ? r.sessions : [{ ...r, name: 'main' }];
      for (const s of sessions) {
        if (s.state === 'closed') continue;
        const waits = s.asked != null || s.state === 'waiting' || !!s.attention || asking.has(`${r.root}::${s.name}`);
        items.push({
          root: r.root,
          session: s.name,
          label: s.name === 'main' ? label : `${label} / ${s.name}`,
          agent: s.agent,
          review: s.name === 'main' ? r : null,
          unread: s.unread,
          rank: waits ? 0 : s.state === 'working' ? 1 : s.unread ? 2 : 3,
          asked: s.asked || 0,
          ended: s.ended || 0,
        });
      }
    }
    for (const w of state.workspaces) {
      if (listed.has(w.home)) continue;
      listed.add(w.home);
      items.push({ root: w.home, session: 'main', label: labelOf(w.home, w.name || basename(w.home)), agent: '', rank: 3, asked: 0, ended: 0 });
    }
    if (state.activeRoot && !listed.has(state.activeRoot)) {
      items.push({ root: state.activeRoot, session: 'main', label: labelOf(state.activeRoot, basename(state.activeRoot)), agent: '', rank: 3, asked: 0, ended: 0 });
    }
    return items.sort((a, b) =>
      a.rank - b.rank
      || (a.rank === 0 ? a.asked - b.asked : b.ended - a.ended)
      || a.label.localeCompare(b.label));
  }

  const BOARD_SECTIONS = ['Needs you', 'Working', 'Unread', 'Recent'];
  const BOARD_DOTS = [
    '<span class="dot-attn">!</span>',
    '<span class="dot-working">●</span>',
    '<span class="dot-unread">●</span>',
    '<span class="dot-idle">·</span>',
  ];

  function compactLines(n) {
    if (n < 1000) return String(n);
    for (const [scale, unit] of [[1000, 'k'], [1e6, 'M'], [1e9, 'B']]) {
      if (n < scale * .95) return `.${Math.round(n * 10 / scale)}${unit}`;
      const count = Math.round(n / scale);
      if (count < 100) return count + unit;
    }
    return '∞';
  }

  function reviewStats(review) {
    const { review_additions: added, review_deletions: deleted } = review || {};
    if (!Number.isSafeInteger(added) || !Number.isSafeInteger(deleted) || !(added || deleted)) return '';
    const label = `Awaiting review · ${added} lines added, ${deleted} removed`;
    return `<span class="review-stats" title="${label}" aria-label="${label}"><span>+${compactLines(added)}</span>/<span>-${compactLines(deleted)}</span></span>`;
  }

  function renderWorkspaces() {
    const list = $('workspace-list');
    list.innerHTML = '';
    let section = -1;
    const items = boardItems();
    renderPrevious(items);
    for (const item of items) {
      if (item.rank !== section) {
        section = item.rank;
        const head = document.createElement('div');
        head.className = 'board-section';
        head.textContent = BOARD_SECTIONS[section];
        list.appendChild(head);
      }
      const btn = document.createElement('button');
      const active = item.root === state.activeRoot && item.session === state.activeSession;
      btn.className = `nav-item${active ? ' active' : ''}`;
      const meta = sessionAgent(item.root, item);
      btn.innerHTML = `
        <span class="nav-item-title">${BOARD_DOTS[item.rank]} ${escapeHtml(item.label)}</span>
        <span class="nav-item-meta">${escapeHtml(meta)}${reviewStats(item.review)}</span>
      `;
      btn.onclick = () => openSession(item.root, item.session);
      list.appendChild(btn);
    }
  }

  // Tells the daemon the user saw the session shown, so that its last turn is unread nowhere:
  // only while the page is in front.
  function markSeen() {
    if (!state.activeRoot || document.visibilityState !== 'visible' || $('tab-chat').classList.contains('hidden')) return;
    renderPrevious(boardItems());
    rpc('dev/seen', { root: state.activeRoot, session: state.activeSession }).catch(() => {});
  }
  document.addEventListener('visibilitychange', markSeen);

  function renderSessions() {
    const list = $('session-list');
    list.innerHTML = '';
    for (const s of state.sessions) {
      const btn = document.createElement('button');
      const active = s.name === state.activeSession;
      btn.className = `nav-item${active ? ' active' : ''}`;
      const dot =
        s.attention ? '<span class="dot-attn">!</span>' :
        s.state === 'working' ? '<span class="dot-working">●</span>' :
        '<span class="dot-idle">·</span>';
      const branch = s.isolated && s.isolated.branch ? ` ⎇ ${s.isolated.branch}` : '';
      btn.innerHTML = `
        <span class="nav-item-title">${dot} ${escapeHtml(s.name + branch)}</span>
        <span class="nav-item-meta">${escapeHtml(sessionAgent(state.activeRoot, s))}</span>
      `;
      btn.onclick = () => openSession(state.activeRoot, s.name);
      list.appendChild(btn);
    }
  }

  const wash = $('wash');
  const reducedMotion = matchMedia('(prefers-reduced-motion: reduce)');
  const sky = wash.getContext('2d');
  const field = sky.createImageData(wash.width, wash.height);
  const palette = getComputedStyle(document.documentElement);
  const [slate, apricot, seafoam] = ['--border', '--accent', '--green'].map(name =>
    palette.getPropertyValue(name).trim().slice(1).match(/../g).map(hex => parseInt(hex, 16)));
  const activeTools = new Map();
  const bars = document.querySelectorAll('#agent-status .meter i');
  let beat = 0, tempo = 1 / 2.2;
  let pendingPrint, printed, printUntil = 0;
  const wave = u => Math.cos(2 * Math.PI * (beat - .72 * u));
  let frame, lastFrame, flow = 0, energy = 0, pulseScale = 1, sweep = 1;

  // A single curtain sampled at low resolution. Compress the distance between
  // nearby strands as a fold passes, keeping the rest of the sky in place.
  function paintSky(t, activity) {
    // Keep the full beat for the meter and only a hint of it in the sky.
    const strength = .12 * activity;
    const { width, height, data } = field;
    const { sin, cos } = Math;
    for (let x = 0; x < width; x++) {
      const u = x / width;
      const pulse = strength * pulseScale * wave(u);
      const bend = 5 * u + .8 * sin(7 * u - t) + .5 * cos(11 * u + .7 * t);
      const fold = (.5 + .5 * cos(7 * u - 1.65 * t + sin(t))) ** 5 * strength * (1 - .8 * sweep);
      const phase = bend + .8 * fold + .5 * sin(t * .6);
      const edge = .44 + .18 * strength + .13 * sin(phase + t) + .07 * cos(2.6 * phase - t * .8) - .12 * fold + .045 * pulse;
      const warm = .5 + .5 * sin(phase + 2 - .7 * t);
      const mint = (1 - warm) * (.8 + .2 * cos(phase - .4 * t));
      const blend = c => slate[c] * (1 - warm - mint) + apricot[c] * warm + seafoam[c] * mint;
      const r = blend(0), g = blend(1), b = blend(2);
      const rays = .04 * sin(19 * phase + t) + .025 * cos(37 * phase - t);
      const light = .34 + strength * (.46 + rays + .22 * fold) + .13 * pulse;
      for (let y = 0; y < height; y++) {
        const d = y / height - edge;
        const glow = light / (1 + d * d * (d < 0 ? 6 : 32));
        const i = 4 * (y * width + x);
        data[i] = r;
        data[i + 1] = g;
        data[i + 2] = b;
        data[i + 3] = 255 * glow;
      }
    }
    sky.putImageData(field, 0, 0);
  }

  let rhythm = 'waiting', pendingRhythm, changedAt, holdUntil = 0, gain = 1;

  function activityAt(now) {
    if (now < printUntil && state.atBottom && !$('tab-chat').classList.contains('hidden')) return printed;
    let shell = false;
    for (const updated of activeTools.values()) {
      if (updated === null) continue;
      if (now - updated < 2000) return 'command';
      shell = true;
    }
    return shell ? 'shell' : activeTools.size ? 'tool' : 'waiting';
  }

  function animateMeter(now, step, next) {
    if (pendingRhythm !== next) {
      pendingRhythm = next;
      changedAt = now;
    }
    // Skip fleeting states and switch patterns at the bottom of a short fade.
    if (step > .1) {
      rhythm = next;
      gain = 1;
      holdUntil = 0;
    } else if (holdUntil) {
      // Resume with the latest activity without restarting the pause.
      if (now >= holdUntil) {
        holdUntil = 0;
        rhythm = next;
        gain = Math.min(1, step / .09);
      }
    } else if (next !== rhythm && (next === 'text' || rhythm === 'text' || now - changedAt >= 75)) {
      gain = Math.max(0, gain - step / .065);
      if (!gain) holdUntil = now + 100;
    } else {
      gain = Math.min(1, gain + step / .09);
    }

    const t = now / 1000;
    const syllable = 2 * Math.PI * 4.6 * t + .8 * Math.sin(7 * t);
    bars.forEach((bar, i) => {
      const distance = Math.abs(i - 2);
      let level;
      if (rhythm === 'text') {
        const accent = .72 + .18 * Math.sin(syllable) + .1 * wave(.5);
        const band = .5 + .32 * Math.sin(syllable * (.71 + .14 * i) + 4 * i)
          + .18 * Math.sin(syllable * 1.57 - 2 * i);
        level = (.18 + .82 * band) * accent * (1 - .12 * distance);
      } else if (rhythm === 'thought') {
        level = .1 + .6 * (.5 + .5 * Math.cos(5 * t - distance * 1.5));
      } else if (rhythm === 'command') {
        level = .45 + .34 * Math.sin(18 * t) * (i % 2 ? 1 : -1);
      } else if (rhythm === 'shell') {
        level = distance ? .06 : .37 + .3 * Math.cos(3 * t);
      } else if (rhythm === 'tool') {
        level = .35 + .26 * Math.cos(9 * t);
      } else {
        level = .63 * (.5 + .5 * wave(i / (bars.length - 1))) ** 3;
      }
      bar.style.transform = `scaleY(${.14 + .86 * gain * level})`;
    });
  }

  const periods = { waiting: 2.2, thought: 1.26, command: .58, shell: 2.1, tool: .7, text: .91 };

  function animateSky(now) {
    const active = wash.classList.contains('stirring');
    const dt = (now - lastFrame) / 1000;
    if (dt >= (active || energy > .1 ? .031 : .125)) {
      lastFrame = now;
      energy += (Number(active) - energy) * (1 - Math.exp(-dt * (active ? 4 : .8)));
      const step = Math.min(dt, .15);
      const mode = active ? activityAt(now) : 'waiting';
      const ease = 1 - Math.exp(-step / .28);
      sweep += (Number(active && (mode === 'waiting' || mode === 'shell')) - sweep) * ease;
      flow += step * (.055 + .075 * energy * (1 - .45 * sweep));
      tempo += (1 / periods[mode] - tempo) * ease;
      pulseScale += ((mode === 'text' ? .65 : 1) - pulseScale) * ease;
      beat = (beat + step * energy * tempo) % 1;
      if (active) animateMeter(now, step, mode);
      paintSky(flow, energy);
    }
    frame = requestAnimationFrame(animateSky);
  }

  function stir(active) {
    wash.classList.toggle('stirring', active);
    if (!active) {
      rhythm = pendingRhythm = 'waiting';
      holdUntil = 0;
      gain = 0;
    }
    cancelAnimationFrame(frame);
    if (document.hidden || reducedMotion.matches) return;
    lastFrame = performance.now();
    paintSky(flow, energy);
    frame = requestAnimationFrame(animateSky);
  }
  const resumeSky = () => stir(wash.classList.contains('stirring'));
  reducedMotion.addEventListener('change', resumeSky);
  document.addEventListener('visibilitychange', resumeSky);

  function setAgentStatus(label, kind = '') {
    const status = $('agent-status');
    if (status.className !== kind) {
      if ((kind === 'working') !== wash.classList.contains('stirring')) stir(kind === 'working');
      status.className = kind;
    }
    if ($('agent-label').textContent !== label) $('agent-label').textContent = label;
  }

  function renderHeader() {
    const ws = state.workspaces.find((w) => w.home === state.activeRoot);
    $('btn-delete-ws').classList.toggle('hidden', !scratch(ws));
    const wsLabel = (ws && ws.name) || basename(state.activeRoot) || 'dev';
    $('active-title').textContent = `${wsLabel} / ${state.activeSession}`;

    const info = state.sessionInfo;
    const busy = info && info.state === 'working';
    const parts = [];
    const agent = info && sessionAgent(state.activeRoot, info);
    $('active-subtitle').textContent = agent || '';
    if (state.ws && state.ws.readyState !== WebSocket.OPEN) setAgentStatus('Offline');
    else if (info?.waiting) {
      const question = [...state.permissions.values()].some(p => p.form && p.root === state.activeRoot && (p.session || 'main') === state.activeSession);
      setAgentStatus(question ? 'Needs an answer' : 'Needs permission', 'waiting');
    }
    else if (busy) setAgentStatus('Working', 'working');
    else setAgentStatus('Idle', 'idle');
    // Commands the agent left running: `dev/roots` lists them, by session.
    const all = localRoots.concat(...Object.values(peer.roots));
    const told = all.find((r) => r.root === state.activeRoot);
    const listed =
      told && state.activeSession !== 'main'
        ? (told.sessions || []).find((s) => s.name === state.activeSession)
        : told;
    const shells = (listed && listed.shells) || [];
    if (shells.length) parts.push(`${shells.length} in background`);
    if (info && info.usage && info.usage.size) {
      const pct = Math.round(((info.usage.used || 0) / info.usage.size) * 100);
      parts.push(`${pct}% of context used`);
    }
    $('session-details').textContent = parts.join(' · ');
    $('btn-cancel').classList.toggle('hidden', !busy);
    $('btn-send').textContent = busy ? 'Queue' : 'Send';
  }

  function renderAgentSelect() {
    const sel = $('sel-agent');
    sel.innerHTML = '';
    for (const a of state.agents) {
      if (!a.available) continue;
      const opt = document.createElement('option');
      opt.value = a.id;
      opt.textContent = a.name || a.id;
      sel.appendChild(opt);
    }
  }

  function renderConfigSelectors() {
    const info = state.sessionInfo;
    $('sel-agent').value = sessionAgent(state.activeRoot, info);
    const options = (info && info.config) || [];
    bindConfigSelect('sel-model', options.find((o) => o.category === 'model' || o.id === 'model'));
    bindConfigSelect('sel-effort', options.find((o) => o.category === 'thought_level' || o.id === 'effort' || o.id === 'reasoning_effort'));
    bindConfigSelect('sel-mode', options.find((o) => o.category === 'mode' || o.id === 'mode' || o.id === 'approvals'));
  }

  function bindConfigSelect(elId, opt) {
    const el = $(elId);
    if (!opt || !Array.isArray(opt.options) || !opt.options.length) {
      el.classList.add('hidden');
      return;
    }
    el.classList.remove('hidden');
    el.innerHTML = '';
    for (const choice of opt.options) {
      const o = document.createElement('option');
      o.value = choice.value;
      o.textContent = choice.name || choice.value;
      if (choice.value === opt.value) o.selected = true;
      el.appendChild(o);
    }
    el.onchange = async () => {
      try {
        await rpc('dev/setConfig', {
          root: state.activeRoot,
          session: state.activeSession,
          id: opt.id,
          value: el.value,
        });
      } catch (e) {
        showToast(e.message);
      }
    };
  }

  function closeQuestion(p) {
    const key = `${p.root}::${p.session || 'main'}::${p.id}`;
    const question = state.permissions.get(key);
    if (!question?.form) return;
    question.dialog?.remove();
    state.permissions.delete(key);
    if (state.sessionInfo) state.sessionInfo.waiting = [...state.permissions.values()].some(
      q => q.root === state.activeRoot && (q.session || 'main') === state.activeSession);
    renderHeader();
    renderAttention();
    renderWorkspaces();
  }

  // Keep the live form outside the attention bar, which is rebuilt on every board update.
  function openQuestion(p) {
    if (p.dialog) return p.dialog.showModal();
    const dialog = document.createElement('dialog');
    p.dialog = dialog;
    dialog.className = 'question';
    dialog.setAttribute('aria-label', 'Agent question');
    document.body.append(dialog);
    const add = (parent, tag, text) => {
      const el = document.createElement(tag);
      if (text != null) el.textContent = text;
      parent.append(el);
      return el;
    };
    add(dialog, 'small', [basename(p.root), p.session || 'main', p.agent].filter(Boolean).join(' / '));
    add(dialog, 'div', p.title);
    const schema = p.form;
    if (schema.title) add(dialog, 'strong', schema.title);
    if (schema.description) add(dialog, 'p', schema.description);
    const pages = [];
    const read = [];
    const props = schema.properties || {};
    const companion = k => /^question_\d+_custom$/.test(k) && Object.hasOwn(props, k.slice(0, -7));
    let supported = true;
    function field(page, key) {
      const f = props[key];
      const required = schema.required?.includes(key);
      add(page, 'strong', (f.title || key) + (required ? ' *' : ''));
      if (f.description) add(page, 'div', f.description);
      const multi = f.type === 'array';
      const source = multi ? f.items : f;
      const choices = f.type === 'boolean' ? [{const:true,title:'Yes'}, {const:false,title:'No'}]
        : source?.oneOf || source?.anyOf || source?.enum?.map((v,i) => ({const:v,title:source.enumNames?.[i] || v}));
      if (choices?.length) {
        const inputs = choices.map(o => {
          const label = add(page, 'label');
          const input = add(label, 'input');
          input.type = multi ? 'checkbox' : 'radio';
          input.name = 'question-' + read.length;
          const body = add(label, 'span', o.title || o.const);
          if (o.description) add(body, 'small', o.description);
          const preview = o._meta?.['_claude/askUserQuestionOption']?.preview;
          if (preview) add(body, 'pre', preview);
          return input;
        });
        if (!required && !multi) {
          const clear = add(page, 'button', 'Clear choice');
          clear.onclick = () => inputs.forEach(input => input.checked = false);
        }
        read.push(() => {
          const selected = choices.filter((_,i) => inputs[i].checked).map(o => o.const);
          if ((required && !selected.length) || (selected.length && selected.length < f.minItems) ||
              (f.maxItems != null && selected.length > f.maxItems)) throw Error('Check the number of choices for ' + (f.title || key));
          return [key, multi && selected.length ? selected : selected[0]];
        });
      } else if (['string','number','integer'].includes(f.type)) {
        const input = add(page, f.type === 'string' ? 'textarea' : 'input');
        input.setAttribute('aria-label', f.title || key);
        input.required = !!required;
        if (f.type !== 'string') {
          input.type = 'number';
          input.step = f.type === 'integer' ? '1' : 'any';
          if (f.minimum != null) input.min = f.minimum;
          if (f.maximum != null) input.max = f.maximum;
        } else {
          if (f.minLength != null) input.minLength = f.minLength;
          if (f.maxLength != null) input.maxLength = f.maxLength;
        }
        read.push(() => {
          if (!input.reportValidity()) throw Error('Check ' + (f.title || key));
          return [key, input.value === '' ? undefined : f.type === 'string' ? input.value : input.valueAsNumber];
        });
      } else {
        supported = false;
        add(page, 'div', 'Unsupported question type');
      }
    }
    for (const key of Object.keys(props).filter(k => !companion(k))) {
      const page = add(dialog, 'section');
      pages.push(page);
      const start = read.length;
      field(page, key);
      if (companion(key + '_custom') && Object.hasOwn(props, key + '_custom')) field(page, key + '_custom');
      const checks = read.slice(start);
      page.validate = () => checks.forEach(fn => fn());
    }
    const error = add(dialog, 'div');
    error.setAttribute('role', 'alert');
    const actions = add(dialog, 'footer');
    async function send(answer) {
      actions.inert = true;
      try {
        await rpc('dev/permissionReply', {root:p.root, session:p.session || 'main', id:p.id, answer});
        closeQuestion(p);
      } catch (e) {
        error.textContent = e.message;
        actions.inert = false;
      }
    }
    function show(i) {
      pages.forEach((page,n) => page.hidden = n !== i);
      error.textContent = '';
      actions.replaceChildren();
      add(actions, 'button', 'Later').onclick = () => dialog.close();
      add(actions, 'button', 'Decline').onclick = () => send({action:'decline'});
      if (i) add(actions, 'button', 'Back').onclick = () => show(i - 1);
      const more = i + 1 < pages.length;
      const submit = add(actions, 'button', more ? `Next · ${i+1}/${pages.length}` : pages.length ? 'Submit' : 'Accept');
      submit.disabled = !supported;
      submit.onclick = () => {
        try {
          if (more) {
            pages[i].validate();
            return show(i + 1);
          }
          send({action:'accept', content:Object.fromEntries(read.map(fn => fn()))});
        } catch (e) { error.textContent = e.message; }
      };
      dialog.scrollTop = 0;
    }
    show(0);
    dialog.showModal();
  }

  function renderAttention() {
    const bar = $('attention-bar');
    bar.innerHTML = '';
    const perms = Array.from(state.permissions.values());
    const bgAlerts = [];
    for (const r of state.roots) {
      const allSessions = [
        { name: 'main', attention: r.attention, root: r.root },
        ...((r.sessions || []).map((s) => ({ name: s.name, attention: s.attention, root: r.root }))),
      ];
      for (const s of allSessions) {
        if (!s.attention) continue;
        if (s.root === state.activeRoot && s.name === state.activeSession) continue;
        const hasPermCard = perms.some((p) => p.root === s.root && (p.session || 'main') === s.name);
        if (!hasPermCard) bgAlerts.push(s);
      }
    }
    if (!perms.length && !state.heldMessages.length && !bgAlerts.length) {
      bar.classList.add('hidden');
      return;
    }
    bar.classList.remove('hidden');

    for (const bg of bgAlerts) {
      const card = document.createElement('div');
      card.className = 'attn-card';
      const label = `${basename(bg.root)} / ${bg.name}`;
      card.innerHTML = `
        <div style="display:flex;justify-content:space-between;align-items:center;gap:8px">
          <div class="attn-head" style="margin:0">⚡ ${escapeHtml(label)} needs attention (${escapeHtml(bg.attention)})</div>
          <button class="btn compact primary">Open</button>
        </div>
      `;
      card.querySelector('button').onclick = () => openSession(bg.root, bg.name);
      bar.appendChild(card);
    }

    for (const p of perms) {
      const card = document.createElement('div');
      card.className = 'attn-card';
      const where = `${basename(p.root)} / ${p.session || 'main'}`;
      if (p.form) {
        const button = document.createElement('button');
        button.className = 'btn question-open';
        button.textContent = `Answer · ${where} — ${p.title}`;
        button.onclick = () => openQuestion(p);
        bar.append(button);
        continue;
      }
      const detail = p.command || p.description || (p.locations && p.locations.map((l) => l.path).join(', ')) || '';
      card.innerHTML = `
        <div class="attn-head">🔒 [${escapeHtml(where)}] ${escapeHtml(p.title || 'Permission requested')}</div>
        ${detail ? `<div class="attn-detail">${escapeHtml(detail)}</div>` : ''}
        <div class="attn-buttons"></div>
      `;
      const btnRow = card.querySelector('.attn-buttons');
      // A request to open a link (an MCP server's sign-in): allowing it opens nothing, so it
      // is given to open first.
      const url = p.input && typeof p.input.url === 'string' && /^https?:\/\/\S+$/.test(p.input.url) ? p.input.url : null;
      if (url) {
        const a = document.createElement('a');
        a.className = 'btn compact';
        a.href = url;
        a.target = '_blank';
        a.rel = 'noopener noreferrer';
        a.textContent = 'Open the link';
        btnRow.appendChild(a);
      }
      for (const opt of p.options || []) {
        const b = document.createElement('button');
        const isAllow = (opt.kind || '').startsWith('allow') || opt.id === 'always';
        b.className = `btn compact ${isAllow ? 'success' : ''}`;
        b.textContent = opt.name || opt.id;
        b.onclick = async () => {
          try {
            await rpc('dev/permissionReply', {
              root: p.root,
              session: p.session || 'main',
              id: p.id,
              option_id: opt.id,
            });
            state.permissions.delete(`${p.root}::${p.session || 'main'}::${p.id}`);
            if (state.sessionInfo) state.sessionInfo.waiting = Array.from(state.permissions.values()).some(
              perm => perm.root === state.activeRoot && (perm.session || 'main') === state.activeSession);
            renderHeader();
            renderAttention();
          } catch (e) {
            showToast(e.message);
          }
        };
        btnRow.appendChild(b);
      }
      bar.appendChild(card);
    }

    for (const m of state.heldMessages) {
      const card = document.createElement('div');
      card.className = 'attn-card';
      card.innerHTML = `
        <div class="attn-head">⏸ Held message from ${escapeHtml(m.from || 'session')}</div>
        <div class="attn-detail">${escapeHtml(m.text || '')}</div>
        <div class="attn-buttons">
          <button class="btn compact success" data-act="release">Release &amp; Run</button>
          <button class="btn compact danger" data-act="drop">Drop</button>
        </div>
      `;
      card.querySelector('[data-act="release"]').onclick = async () => {
        await rpc('dev/session/release', { root: state.activeRoot, session: state.activeSession, id: m.id }).catch((e) => showToast(e.message));
        refreshHeldMessages();
      };
      card.querySelector('[data-act="drop"]').onclick = async () => {
        await rpc('dev/session/drop', { root: state.activeRoot, session: state.activeSession, id: m.id }).catch((e) => showToast(e.message));
        refreshHeldMessages();
      };
      bar.appendChild(card);
    }
  }

  // Transcript rendering with rAF-coalesced incremental DOM patching
  const queued = new Map();
  const readImages = new Map();

  function resetActivity() {
    printUntil = 0;
    pendingPrint = null;
    activeTools.clear();
  }

  function ingestReplay(events) {
    resetActivity();
    queued.clear();
    readImages.clear();
    $('queue').replaceChildren();
    queueDirty = true;
    state.events = [];
    state.toolMap.clear();
    state.eventNodes = [];
    state.toolNodes.clear();
    state.dirtyFull = true;
    state.dirtyLast = false;
    state.dirtyTools.clear();
    for (const ev of events) {
      appendOrMergeEvent(ev, false);
    }
    for (const send of sends.values()) {
      if (send.root !== state.activeRoot || send.session !== state.activeSession) continue;
      if (send.checking && state.ws?.readyState === WebSocket.OPEN) {
        send.checking = false;
        send.failed = true;
      }
      state.events.push(send);
    }
    flushTranscript();
    scrollToBottom(true);
  }

  function applyLiveUpdate(ev) {
    if (!ev || !ev.kind) return;
    if (ev.kind === 'usage') {
      if (!state.sessionInfo) state.sessionInfo = {};
      state.sessionInfo.usage = ev;
      renderHeader();
      return;
    }
    if (ev.kind === 'config') {
      if (!state.sessionInfo) state.sessionInfo = {};
      state.sessionInfo.config = ev.options || [];
      renderConfigSelectors();
      return;
    }
    if (ev.kind === 'turn_started') {
      if (!state.sessionInfo) state.sessionInfo = {};
      if (ev.agent) state.sessionInfo.agent = ev.agent;
      state.sessionInfo.state = 'working';
      renderHeader();
    } else if (ev.kind === 'turn_ended') {
      for (const p of state.permissions.values()) {
        if (p.form && p.root === state.activeRoot && (p.session || 'main') === state.activeSession) closeQuestion(p);
      }
      markSeen();
      if (!state.sessionInfo) state.sessionInfo = {};
      state.sessionInfo.state = 'idle';
      state.sessionInfo.waiting = false;
      renderHeader();
      updateReviewBadge();
    }

    appendOrMergeEvent(ev, true);
    if (!state.rafScheduled) {
      state.rafScheduled = true;
      requestAnimationFrame(() => {
        state.rafScheduled = false;
        flushTranscript();
        if (pendingPrint) {
          printed = pendingPrint;
          pendingPrint = null;
          printUntil = document.hidden || !state.atBottom || $('tab-chat').classList.contains('hidden')
            ? 0 : performance.now() + (printed === 'text' ? 200 : 550);
        }
        if (state.atBottom) {
          scrollToBottom(false);
        } else {
          state.unseenOutput = true;
          updateFollowPill();
        }
      });
    }
  }

  // A send may outlive its WebSocket. Keep it separate from the editable draft
  // until its client_id is acknowledged, including by replay after a reconnect.
  const sends = new Map();
  const sendKey = id => `dev:send:${id}`;
  try {
    for (const key of Object.keys(localStorage)) {
      if (!key.startsWith('dev:send:')) continue;
      const send = JSON.parse(localStorage.getItem(key));
      sends.set(send.client_id, { ...send, failed: true });
    }
  } catch (_) {}

  function settleSending(id) {
    const send = sends.get(id);
    if (!send) return;
    sends.delete(id);
    try { localStorage.removeItem(sendKey(id)); } catch (_) {}
    const at = state.events.indexOf(send);
    if (at >= 0) {
      state.events.splice(at, 1);
      state.dirtyFull = true;
    }
  }

  function acknowledge(ev) {
    if (!sends.size) return;
    if (ev.kind === 'queued' || ev.kind === 'turn_started' || ev.kind === 'steered') {
      settleSending(ev.client_id);
      for (const merged of ev.merged || []) settleSending(merged.client_id);
    }
  }

  function editMessage(text, root, session) {
    const current = root === state.activeRoot && session === state.activeSession;
    const images = Array.from(text.matchAll(imagePattern), m => m[1]);
    if (images.length) {
      const key = imageKey(root, session);
      setImages(key, [...draftImages(key), ...images]);
      text = text.replace(imagePattern, '').trim();
    }
    const draft = current ? promptBox.value : loadDraft(root, session);
    const value = draft ? `${draft}\n\n${text}` : text;
    saveDraft(value, root, session);
    if (current) {
      promptBox.value = value;
      fitPrompt();
      promptBox.focus();
    }
  }

  function appendOrMergeEvent(ev, live) {
    if (ev.parent) return; // Subagent internal tool calls stay summarized under parent Agent call
    const k = ev.kind;
    if (k === 'commands' || k === 'usage' || k === 'config' || k === 'compaction_summary') return;

    if (k === 'turn_started' || k === 'turn_ended') {
      resetActivity();
    } else if (k === 'tool_call' || k === 'tool_call_update') {
      if (['completed', 'failed', 'cancelled'].includes(ev.status)) {
        activeTools.delete(ev.id);
      } else {
        // ACP updates can omit the tool kind. A quiet shell is still running.
        const shell = ev.tool_kind === 'execute' || ['Bash', 'Shell', 'shell'].includes(ev.tool_name)
          || activeTools.get(ev.id) != null;
        activeTools.set(ev.id, shell ? performance.now() : null);
      }
    } else if (live && (k === 'message' || k === 'thought') && ev.text?.trim()) {
      pendingPrint = k === 'message' ? 'text' : 'thought';
    }

    acknowledge(ev);
    if (k === 'image_link') {
      const message = state.events.findLast(x => x.kind === 'message' && x.seq === ev.message_seq);
      if (message) {
        message.snapshots ??= new Map();
        message.snapshots.set(ev.label, ev.image);
        state.dirtyFull = true;
      }
      return;
    }
    if (k === 'queued') {
      queued.set(ev.id, ev);
      queueDirty = true;
      return;
    }
    if (k === 'unqueued') {
      const note = removeQueued(ev.id);
      if (ev.error && note) state.events.push({ kind: 'failed', text: note, error: ev.error });
      return;
    }
    if (k === 'turn_started') {
      if (ev.queue_id !== undefined) removeQueued(ev.queue_id);
      for (const merged of ev.merged || []) removeQueued(merged.queue_id);
      if (!ev.from && ev.note?.trim() === '/compact') {
        const last = state.events.at(-1);
        const reason = last?.kind === 'note' && last.text?.match(/^(context at .+): compacting it$/);
        const pending = { kind: 'compaction', command: ev.note, reason: reason?.[1], status: 'requested' };
        if (reason) {
          Object.assign(last, pending);
          state.dirtyFull = true;
        } else {
          state.events.push(pending);
        }
        return;
      }
      state.events.push({ kind: 'prompt', text: ev.note || '(sketch)', from: ev.from });
      return;
    }
    if (k === 'steered') {
      state.events.push({ kind: 'prompt', text: ev.note || '', from: ev.from, steered: true });
      return;
    }
    if ((k === 'message' || k === 'thought') && state.events.length) {
      const last = state.events[state.events.length - 1];
      if (last.kind === k) {
        last.text = (last.text || '') + (ev.text || '');
        last.seq = ev.seq;
        state.dirtyLast = true;
        return;
      }
    }
    if (k === 'tool_call') {
      const copy = Object.assign({}, ev);
      state.toolMap.set(ev.id, copy);
      state.events.push(copy);
      return;
    }
    if (k === 'tool_call_update') {
      const existing = state.toolMap.get(ev.id);
      if (existing) {
        if (ev.title) existing.title = ev.title;
        if (ev.status) existing.status = ev.status;
        if (ev.locations) existing.locations = ev.locations;
        if (ev.content) existing.content = ev.content;
        // The daemon emits the captured image immediately before the tool completion.
        const prev = state.events.at(-1);
        if (ev.status === 'completed' && existing.tool_name === 'Read' &&
            existing.locations?.length === 1 && prev?.kind === 'image' && prev.seq + 1 === ev.seq) {
          readImages.set(existing.locations[0].path, prev.image);
        }
        state.dirtyTools.add(ev.id);
      } else if (!live) {
        state.events.push(Object.assign({ kind: 'tool_call' }, ev));
      }
      return;
    }
    if (k === 'compaction') {
      const latest = state.events.findLast((x) => ['compaction', 'prompt', 'turn_ended'].includes(x.kind));
      const existing = latest?.kind === 'compaction' && latest.status === 'requested' ? latest :
        state.events.findLast((x) => x.kind === 'compaction' && x.id === ev.id);
      if (existing) {
        if (existing.status === 'requested') existing.status = 'started';
        Object.assign(existing, ev);
        state.dirtyFull = true;
        return;
      }
    }
    const copy = Object.assign({}, ev);
    if (k === 'message' && readImages.size) copy.snapshots = new Map(readImages);
    state.events.push(copy);
  }

  let queueDirty = false;

  function removeQueued(id) {
    const event = queued.get(id);
    if (queued.delete(id)) queueDirty = true;
    return event?.note;
  }

  // Match the daemon's hand-off: only consecutive ordinary prompts go together.
  function queueGroups() {
    const groups = [];
    for (const ev of queued.values()) {
      const note = ev.note || '';
      const merge = ev.mode === 'raw' && !ev.from && !!note.trim() && !note.trimStart().startsWith('/');
      const last = groups.at(-1);
      if (merge && last?.merge) {
        last.ids.push(ev.id);
        last.note += '\n\n' + note;
      } else {
        groups.push({ ids: [ev.id], note, merge });
      }
    }
    return groups;
  }

  function renderQueue() {
    queueDirty = false;
    const list = $('queue');
    const open = new Set([...list.querySelectorAll('details[open]')].map(el => el.dataset.id));
    const groups = queueGroups();
    const root = state.activeRoot;
    const session = state.activeSession;
    list.replaceChildren();
    for (const group of groups) {
      const { ids, note, merge } = group;
      const div = document.createElement('div');
      div.className = 'ev-queued';
      const label = ids.length > 1 ? `Queued · ${ids.length} messages` : 'Queued';
      div.innerHTML = `<details><summary data-label="${label}">${escapeHtml(imageLabel(note) || 'Sketch')}</summary></details>
        <div class="queue-actions">
          <button class="chip-btn" title="Remove from queue and edit">Edit</button>
          ${merge ? '<button class="chip-btn send-now">Send now</button>' : ''}
        </div>`;
      const details = div.querySelector('details');
      details.dataset.id = ids[0];
      details.open = open.has(details.dataset.id);
      for (const button of div.querySelectorAll('button')) button.onclick = async () => {
        for (const b of div.querySelectorAll('button')) b.disabled = true;
        await takeQueued(group, button.classList.contains('send-now'), root, session);
        for (const b of div.querySelectorAll('button')) b.disabled = false;
      };
      list.appendChild(div);
    }
    if (!open.size) list.scrollTop = list.scrollHeight;
  }

  async function takeQueued({ ids, note }, steer, root, session) {
    const target = ids.length === 1 ? { id: ids[0] } : { ids };
    try {
      await rpc('dev/unqueue', { root, session, ...target });
    } catch (e) {
      if (e.message === 'connection lost') {
        editMessage(note, root, session);
        return showToast('Saved a draft. Check the queue before resending.');
      }
      return showToast(e.message === 'no such queued send' ? 'The queue changed before you tapped.' : e.message);
    }
    if (steer) sendPrompt(root, session, note, true);
    else editMessage(note, root, session);
  }

  const previewObserver = new IntersectionObserver(entries => {
    for (const { target, isIntersecting } of entries) {
      if (!isIntersecting || !target.isConnected) continue;
      previewObserver.unobserve(target);
      target.loadPreview();
    }
  }, { root: $('transcript'), rootMargin: '240px' });

  function imagePreview(id, artifact) {
    const { activeRoot: root, activeSession: session } = state;
    const button = document.createElement('button');
    button.className = 'chat-image';
    button.type = 'button';
    button.textContent = 'Loading image…';
    button.disabled = true;
    button.loadPreview = async () => {
      button.disabled = true;
      try {
        const url = await readImage(id, root, session, artifact);
        if (!button.isConnected) return;
        const img = new Image();
        img.alt = artifact ? 'Agent image' : 'Attachment';
        img.src = url;
        await img.decode();
        if (!button.isConnected) return;
        button.replaceChildren(img);
        button.onclick = () => viewImage(url);
        if (state.atBottom && button.offsetWidth) scrollToBottom(true);
      } catch {
        button.textContent = 'Image unavailable · Retry';
        button.onclick = button.loadPreview;
      }
      button.disabled = false;
    };
    previewObserver.observe(button);
    return button;
  }

  // Markdown may reuse a preview already in this conversation. Never fetch its URL or path.
  function renderMessage(div, ev) {
    for (const preview of div.querySelectorAll('.chat-image')) previewObserver.unobserve(preview);
    div.innerHTML = renderMarkdownLite(ev.text || '');
    if (!ev.snapshots || !ev.text.includes('![')) return;
    for (const p of div.querySelectorAll('p')) {
      for (const node of [...p.childNodes]) {
        if (node.nodeType !== Node.TEXT_NODE) continue;
        const match = /^!\[([^\]]*)\]\((\/[^\n]+)\)$/.exec(node.data.trim());
        const id = match && ev.snapshots.get(match[2]);
        if (!id) continue;
        const label = document.createElement('small');
        label.textContent = match[1] ? match[1] + ' · saved preview' : 'Saved preview';
        node.replaceWith(label, imagePreview(id, true));
      }
    }
  }

  function buildEventNode(ev) {
    if (ev.kind === 'image') return imagePreview(ev.image, true);
    if (ev.kind === 'prompt') {
      const div = document.createElement('div');
      div.className = 'ev-prompt';
      const tag = ev.from
        ? `<div class="ev-from-tag">◆ from ${escapeHtml(ev.from)}${ev.steered ? ' · steered' : ''}</div>`
        : ev.steered
        ? `<div class="ev-from-tag">steered</div>`
        : '';
      const text = ev.text || '';
      div.innerHTML = tag + swatches(escapeHtml(text.replace(imagePattern, '').replace(/^\n+/, '')));
      for (const [, id] of text.matchAll(imagePattern)) {
        div.appendChild(imagePreview(id, false));
      }
      return div;
    }
    if (ev.kind === 'failed' || (ev.kind === 'sending' && ev.failed)) {
      const div = document.createElement('div');
      div.className = 'ev-prompt ev-unconfirmed';
      const status = ev.error ? `Not sent · ${ev.error}` : 'No receipt after reconnecting. Sending again may create a duplicate.';
      div.innerHTML = `<div class="ev-from-tag">${escapeHtml(status)}</div>${escapeHtml(imageLabel(ev.text))}<div class="inline-actions"><button class="chip-btn">Edit</button></div>`;
      const actions = div.lastElementChild;
      const root = state.activeRoot;
      const session = state.activeSession;
      const dismiss = () => {
        settleSending(ev.client_id);
        flushTranscript();
      };
      actions.firstElementChild.onclick = () => {
        editMessage(ev.text, root, session);
        if (ev.client_id) dismiss();
      };
      if (ev.client_id) {
        const retry = document.createElement('button');
        retry.className = 'chip-btn';
        retry.textContent = ev.error ? 'Retry' : 'Send again';
        retry.onclick = () => {
          if (!sends.has(ev.client_id)) return;
          if (state.ws?.readyState !== WebSocket.OPEN) return offlineNotice('Waiting for a connection');
          sendPrompt(root, session, ev.text, !!ev.steer, ev.agent);
          dismiss();
        };
        actions.appendChild(retry);
        const button = document.createElement('button');
        button.className = 'chip-btn';
        button.textContent = 'Dismiss';
        button.onclick = dismiss;
        actions.appendChild(button);
      }
      return div;
    }
    if (ev.kind === 'sending') {
      const div = document.createElement('div');
      div.className = 'ev-prompt ev-sending';
      div.innerHTML = `<div class="ev-from-tag">${ev.checking ? 'Waiting to reconnect and check delivery…' : 'sending…'}</div>${escapeHtml(imageLabel(ev.text))}`;
      return div;
    }
    if (ev.kind === 'message') {
      const div = document.createElement('div');
      div.className = 'ev-message';
      renderMessage(div, ev);
      return div;
    }
    if (ev.kind === 'thought') {
      // Spelled out in the conversation, apart from the replies by its look.
      const div = document.createElement('div');
      div.className = 'ev-thought';
      patchThoughtNode(div, ev);
      return div;
    }
    if (ev.kind === 'tool_call') {
      const det = document.createElement('details');
      det.className = 'ev-tool';
      const sum = document.createElement('summary');
      const body = document.createElement('div');
      body.className = 'ev-tool-body';
      det.append(sum, body);
      patchToolNode(det, ev);
      if (ev.id) state.toolNodes.set(ev.id, det);
      return det;
    }
    if (ev.kind === 'compaction') {
      const div = document.createElement(ev.command ? 'details' : 'div');
      div.className = 'ev-note';
      const range = ev.before && ev.after ? ` · ${fmtTokens(ev.before)} → ${fmtTokens(ev.after)}` : '';
      const label = {
        requested: 'Compaction requested', started: 'Compacting conversation…',
        failed: 'Compaction failed', cancelled: 'Compaction cancelled',
        completed: 'Conversation compacted',
      }[ev.status] || 'Conversation compaction';
      const reason = ev.reason || (ev.command ? 'manual request' : ev.trigger === 'auto' ? 'automatic' : ev.trigger);
      const line = ev.command ? document.createElement('summary') : div;
      line.textContent = label + (reason ? ' · ' + reason : '') + range;
      if (ev.command) {
        const code = document.createElement('code');
        code.textContent = ev.command;
        div.append(line, code);
      }
      if (ev.error) div.append(document.createTextNode(' ' + ev.error));
      return div;
    }
    if (ev.kind === 'note') {
      const div = document.createElement('div');
      div.className = 'ev-note';
      div.textContent = `◆ ${ev.text || ''}`;
      return div;
    }
    if (ev.kind === 'error') {
      const div = document.createElement('div');
      div.className = 'ev-error';
      div.textContent = ev.message || 'error';
      return div;
    }
    return null;
  }

  function patchThoughtNode(div, ev) {
    div.textContent = (ev.text || '').trim() || '…';
  }

  // One line per action, cut to the width: the whole of it shows once opened.
  function patchToolNode(det, ev) {
    const icon = ev.status === 'completed' ? '✓' : ev.status === 'failed' ? '✗' : '⋯';
    const sub = ev.subagent ? `[${ev.subagent}] ` : '';
    const title = `${sub}${ev.title || ev.tool_name || 'tool'}`;
    det.firstChild.textContent = `${icon} ${title.replace(/\s+/g, ' ')}`;
    det.classList.toggle('failed', ev.status === 'failed');
    const locs = (ev.locations || []).map((l) => l.path + (l.line ? `:${l.line}` : '')).join('\n');
    det.lastChild.textContent = locs ? `${title}\n\n${locs}` : title;
  }

  function flushTranscript() {
    if (queueDirty) renderQueue();
    const container = $('transcript');
    if (state.dirtyFull) {
      state.dirtyFull = false;
      state.dirtyLast = false;
      state.dirtyTools.clear();
      previewObserver.disconnect();
      state.eventNodes = [];
      state.toolNodes.clear();
      const frag = document.createDocumentFragment();
      for (const ev of state.events) {
        const node = buildEventNode(ev);
        state.eventNodes.push(node);
        if (node) frag.appendChild(node);
      }
      container.replaceChildren(frag);
      return;
    }

    if (state.dirtyLast && state.eventNodes.length > 0) {
      state.dirtyLast = false;
      const idx = state.eventNodes.length - 1;
      const ev = state.events[idx];
      const node = state.eventNodes[idx];
      if (ev && node) {
        if (ev.kind === 'message') renderMessage(node, ev);
        else if (ev.kind === 'thought') patchThoughtNode(node, ev);
      }
    }

    if (state.dirtyTools.size > 0) {
      for (const id of state.dirtyTools) {
        const ev = state.toolMap.get(id);
        const node = state.toolNodes.get(id);
        if (ev && node) patchToolNode(node, ev);
      }
      state.dirtyTools.clear();
    }

    if (state.eventNodes.length < state.events.length) {
      const frag = document.createDocumentFragment();
      for (let i = state.eventNodes.length; i < state.events.length; i++) {
        const node = buildEventNode(state.events[i]);
        state.eventNodes.push(node);
        if (node) frag.appendChild(node);
      }
      container.appendChild(frag);
    }
  }

  function fmtTokens(n) {
    return n >= 1000 ? `${Math.round(n / 1000)}k` : String(n);
  }

  function escapeHtml(s) {
    return String(s)
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;');
  }

  function swatches(escaped) {
    return escaped.replace(/(?<![\w&#/])(█[ \t]*)?(#[\da-f]{6})\b/gi,
      (match, block, hex, offset) => {
        // Bare numeric references can be GitHub issues or PRs, even at six digits.
        if (!block && /^#\d+$/.test(hex) &&
            !/\b(?:colou?r|background|hex|fill|stroke)\s*[:=]?\s*$/i.test(escaped.slice(Math.max(0, offset - 32), offset))) {
          return match;
        }
        const sample = block
          ? `<span style="color:${hex}">${block}</span>`
          : `<span class="swatch" style="background-color:${hex}" aria-hidden="true"></span>`;
        return `<span class="hex-color">${sample}${hex}</span>`;
      });
  }

  // Markdown as agents write it, to HTML: headings, lists, quotes, tables, rules, fenced code,
  // and in a line bold, italics, strike, code and links. All text is escaped before any tag
  // is made, and a fence left open (a reply still streaming) is code to its end.
  function mdInline(text) {
    const kept = [];
    const keep = (html) => `\u0000${kept.push(html) - 1}\u0000`;
    let s = escapeHtml(text)
      .replace(/`([^`\n]+)`/g, (_, code) => keep(`<code>${swatches(code)}</code>`))
      .replace(/\[([^\]\n]+)\]\((https?:\/\/[^\s)]+)\)/g, (_, label, url) =>
        keep(`<a href="${url}" target="_blank" rel="noopener noreferrer">${label}</a>`))
      .replace(/https?:\/\/(?:(?!&(?:gt|lt|quot);)\S)+/g, (found) => {
        const url = found.replace(/[.,;:!?)\]*_]+$/, '');
        return keep(`<a href="${url}" target="_blank" rel="noopener noreferrer">${url}</a>`) + found.slice(url.length);
      })
      .replace(/\*\*([^\s*](?:[^*\n]*[^\s*])?)\*\*/g, '<strong>$1</strong>')
      .replace(/(^|[^\w*])\*([^\s*](?:[^*\n]*[^\s*])?)\*(?![\w*])/g, '$1<em>$2</em>')
      .replace(/(^|[^\w_])_([^\s_](?:[^_\n]*[^\s_])?)_(?![\w_])/g, '$1<em>$2</em>')
      .replace(/~~([^~\n]+)~~/g, '<del>$1</del>');
    return swatches(s).replace(/\u0000(\d+)\u0000/g, (_, i) => kept[Number(i)]);
  }

  const MD_ITEM = /^(\s*)([-*+]|\d+[.)])\s+(.*)$/;
  const MD_RULE = /^\s*([-*_])(\s*\1){2,}\s*$/;
  const MD_TABLE_RULE = /^\s*\|?\s*:?-+:?\s*(\|\s*:?-+:?\s*)*\|?\s*$/;
  const mdCells = (line) => line.trim().replace(/^\||\|$/g, '').split('|').map((c) => c.trim());

  function renderMarkdownLite(text) {
    const lines = String(text).replace(/\r\n?/g, '\n').split('\n');
    let html = '';
    let para = [];
    const lists = []; // open lists, outermost first: { indent, tag }
    const endPara = () => {
      if (para.length) html += `<p>${para.map(mdInline).join('<br>')}</p>`;
      para = [];
    };
    const endLists = (downTo = -1) => {
      while (lists.length && lists[lists.length - 1].indent > downTo) html += `</li></${lists.pop().tag}>`;
    };
    const endAll = () => {
      endPara();
      endLists();
    };
    for (let i = 0; i < lines.length; i++) {
      const line = lines[i];
      const fence = /^\s*(```+|~~~+)/.exec(line);
      if (fence) {
        endPara();
        const body = [];
        for (i++; i < lines.length && !lines[i].trim().startsWith(fence[1]); i++) body.push(lines[i]);
        html += `<pre>${escapeHtml(body.join('\n'))}</pre>`;
        continue;
      }
      if (!line.trim()) {
        endPara();
        // A list goes on over a blank line when an item or an indented line follows.
        const next = lines[i + 1] || '';
        if (lists.length && !MD_ITEM.test(next) && !/^\s+\S/.test(next)) endLists();
        continue;
      }
      const item = MD_ITEM.exec(line);
      if (item && !MD_RULE.test(line)) {
        endPara();
        const indent = item[1].length;
        const tag = /\d/.test(item[2]) ? 'ol' : 'ul';
        endLists(indent);
        const top = lists[lists.length - 1];
        if (top && top.indent === indent && top.tag === tag) {
          html += '</li><li>';
        } else {
          if (top && top.indent === indent) endLists(indent - 1);
          lists.push({ indent, tag });
          html += `<${tag}><li>`;
        }
        html += mdInline(item[3]);
        continue;
      }
      if (lists.length && /^\s+\S/.test(line)) {
        html += `<br>${mdInline(line.trim())}`;
        continue;
      }
      const heading = /^(#{1,6})\s+(.*?)\s*#*\s*$/.exec(line);
      if (heading) {
        endAll();
        html += `<h${heading[1].length}>${mdInline(heading[2])}</h${heading[1].length}>`;
        continue;
      }
      if (MD_RULE.test(line)) {
        endAll();
        html += '<hr>';
        continue;
      }
      if (/^\s*>/.test(line)) {
        endAll();
        const quoted = [];
        for (; i < lines.length && /^\s*>/.test(lines[i]); i++) quoted.push(lines[i].replace(/^\s*>\s?/, ''));
        i--;
        html += `<blockquote>${renderMarkdownLite(quoted.join('\n'))}</blockquote>`;
        continue;
      }
      if (line.includes('|') && MD_TABLE_RULE.test(lines[i + 1] || '') && (lines[i + 1] || '').includes('-')) {
        endAll();
        const row = (cells, tag) => `<tr>${cells.map((c) => `<${tag}>${mdInline(c)}</${tag}>`).join('')}</tr>`;
        html += `<div class="md-table"><table><thead>${row(mdCells(line), 'th')}</thead><tbody>`;
        for (i += 2; i < lines.length && lines[i].includes('|') && lines[i].trim(); i++) html += row(mdCells(lines[i]), 'td');
        i--;
        html += '</tbody></table></div>';
        continue;
      }
      endLists();
      para.push(line);
    }
    endAll();
    return html;
  }

  // The rows of a diff cut where the lines stop following each other: its hunks.
  function hunksOf(rows) {
    const hunks = [];
    let cur = null, o = 0, n = 0;
    for (const r of rows) {
      const jump = cur && ((r.oldLine && r.oldLine !== o + 1) || (r.newLine && r.newLine !== n + 1));
      if (!cur || jump) {
        cur = [];
        hunks.push(cur);
      }
      cur.push(r);
      if (r.oldLine) o = r.oldLine;
      if (r.newLine) n = r.newLine;
    }
    return hunks;
  }

  function scrollToBottom(instant) {
    const el = $('transcript');
    el.scrollTo({ top: el.scrollHeight, behavior: instant ? 'auto' : 'smooth' });
    state.atBottom = true;
    state.unseenOutput = false;
    updateFollowPill();
  }

  function updateFollowPill() {
    const pill = $('follow-pill');
    pill.classList.toggle('hidden', state.atBottom);
    pill.classList.toggle('unseen', state.unseenOutput);
    pill.setAttribute('aria-label', state.unseenOutput ? 'Jump to new output' : 'Jump to bottom');
  }

  // Review & Diff Tab
  async function updateReviewBadge() {
    if (!state.activeRoot) return;
    try {
      const curSession = state.sessions.find((s) => s.name === state.activeSession);
      const tree = curSession && curSession.isolated && curSession.isolated.tree;
      // A session with a tree of its own is reviewed there; else every tree of the workspace,
      // whose home is often no git tree itself.
      const host = hostOf(state.activeRoot);
      const ws = state.workspaces.find((w) => w.home === state.activeRoot);
      const own = qualify(host, tree);
      const roots = own ? [own] : ((ws && ws.trees) || []).map((t) => qualify(host, t.path));
      if (!roots.length) roots.push(state.activeRoot);
      const answers = await Promise.all(roots.map((root) => rpc('dev/review', { root }).catch(() => null)));
      state.reviewFiles = answers.flatMap((rev, i) => ((rev && rev.files) || []).map((f) => ({ ...f, tree: roots[i] })));
      const pill = $('review-count');
      if (state.reviewFiles.length > 0) {
        pill.textContent = String(state.reviewFiles.length);
        pill.classList.remove('hidden');
      } else {
        pill.classList.add('hidden');
      }
      if (!document.querySelector('#tab-review').classList.contains('hidden')) {
        renderReviewList();
      }
    } catch (_) {}
  }

  function renderReviewList() {
    const list = $('review-files');
    list.innerHTML = '';
    if (!state.reviewFiles.length) {
      list.innerHTML = '<div class="muted" style="padding:8px">No unreviewed agent changes.</div>';
      $('review-file-bar').classList.add('hidden');
      $('review-diff').innerHTML = '<div class="empty-state">All clean — nothing waiting for review.</div>';
      return;
    }
    const several = new Set(state.reviewFiles.map((f) => f.tree)).size > 1;
    let shown = null;
    for (const f of state.reviewFiles) {
      if (several && f.tree !== shown) {
        shown = f.tree;
        const head = document.createElement('div');
        head.className = 'muted';
        head.style.padding = '8px 8px 2px';
        head.textContent = basename(f.tree);
        list.appendChild(head);
      }
      const btn = document.createElement('button');
      const active = state.selectedReviewFile === f.path && state.selectedReviewTree === f.tree;
      btn.className = `nav-item${active ? ' active' : ''}`;
      btn.innerHTML = `
        <span class="nav-item-title mono">${escapeHtml(f.path)}</span>
        <span class="nav-item-meta">${f.hunks || 1}h</span>
      `;
      btn.onclick = () => openReviewFile(f.path, f.tree);
      list.appendChild(btn);
    }
  }

  async function openReviewFile(path, tree) {
    state.selectedReviewFile = path;
    state.selectedReviewTree = tree;
    renderReviewList();
    try {
      const res = await rpc('dev/reviewFile', {
        root: state.selectedReviewTree || state.activeRoot,
        path,
        fresh: false,
      });
      state.selectedReviewContent = res.after;
      $('review-file-bar').classList.remove('hidden');
      $('review-file-name').textContent = path;
      renderUnifiedDiff(path, res.before, res.after);
    } catch (e) {
      showToast(e.message);
    }
  }

  function renderUnifiedDiff(path, before, after) {
    const pane = $('review-diff');
    if (before === null && after === null) {
      pane.innerHTML = '<div class="empty-state">Binary or large file skipped.</div>';
      return;
    }
    const oldLines = before ? before.split('\n') : [];
    const newLines = after ? after.split('\n') : [];
    const rows = computeSimpleDiff(oldLines, newLines);
    const frag = document.createDocumentFragment();

    for (const r of rows) {
      const div = document.createElement('div');
      div.className = `diff-row ${r.type === 'add' ? 'diff-add' : r.type === 'del' ? 'diff-del' : ''}`;
      const ln = r.newLine !== null ? r.newLine : r.oldLine;
      const prefix = r.type === 'add' ? '+' : r.type === 'del' ? '-' : ' ';
      div.innerHTML = `<span class="diff-ln">${ln || ''}</span><span>${prefix} ${escapeHtml(r.text)}</span>`;
      div.onclick = () => {
        if (ln && document.getSelection().isCollapsed) quoteIntoPrompt(`[${path} L${ln}]\n\`\`\`\n${r.text}\n\`\`\``);
      };
      frag.appendChild(div);
    }
    pane.replaceChildren(frag);
  }

  // The rows of the diff of `a` to `b` with 3 lines around each change. What the two share at
  // their start and end is set aside first, so that a small change in a long file stays cheap.
  function computeSimpleDiff(a, b) {
    let head = 0;
    while (head < a.length && head < b.length && a[head] === b[head]) head++;
    let tail = 0;
    while (tail < a.length - head && tail < b.length - head
      && a[a.length - 1 - tail] === b[b.length - 1 - tail]) tail++;
    if (head || tail) {
      const rows = diffMiddle(a.slice(head, a.length - tail), b.slice(head, b.length - tail))
        .map((r) => ({ ...r, oldLine: r.oldLine && r.oldLine + head, newLine: r.newLine && r.newLine + head }));
      const before = [], after = [];
      for (let k = Math.max(0, head - 3); k < head; k++) {
        before.push({ type: 'ctx', oldLine: k + 1, newLine: k + 1, text: a[k] });
      }
      for (let k = 0; k < Math.min(3, tail); k++) {
        const o = a.length - tail + k, n = b.length - tail + k;
        after.push({ type: 'ctx', oldLine: o + 1, newLine: n + 1, text: a[o] });
      }
      return rows.length ? before.concat(rows, after) : [];
    }
    return diffMiddle(a, b);
  }

  // Myers' diff: its cost grows with the number of lines that differ, not with the files' size.
  function diffMiddle(a, b) {
    const n = a.length, m = b.length, max = n + m;
    const all = [];
    const whole = () => {
      for (let i = 0; i < n; i++) all.push({ type: 'del', oldLine: i + 1, newLine: null, text: a[i] });
      for (let j = 0; j < m; j++) all.push({ type: 'add', oldLine: null, newLine: j + 1, text: b[j] });
      return all;
    };
    if (!n || !m) return whole();
    // Past this many differing lines the two are shown whole, one after the other.
    const limit = Math.min(max, 4000);
    const v = new Int32Array(2 * limit + 2);
    const trace = [];
    let found = -1;
    for (let d = 0; d <= limit && found < 0; d++) {
      trace.push(v.slice(limit - d, limit + d + 2));
      for (let k = -d; k <= d; k += 2) {
        let x = (k === -d || (k !== d && v[limit + k - 1] < v[limit + k + 1])) ? v[limit + k + 1] : v[limit + k - 1] + 1;
        let y = x - k;
        while (x < n && y < m && a[x] === b[y]) { x++; y++; }
        v[limit + k] = x;
        if (x >= n && y >= m) { found = d; break; }
      }
    }
    if (found < 0) return whole();
    const back = [];
    let x = n, y = m;
    for (let d = found; d > 0; d--) {
      // `trace[d]` is `v` before step d, its diagonals -d..d+1 at 0..2d+1 (an offset of d).
      const t = trace[d], at = (k) => t[k + d];
      const k = x - y;
      const down = k === -d || (k !== d && at(k - 1) < at(k + 1));
      const pk = down ? k + 1 : k - 1;
      const px = at(pk), py = px - pk;
      while (x > px && y > py) { x--; y--; back.push({ type: 'ctx', oldLine: x + 1, newLine: y + 1, text: a[x] }); }
      if (down) { y--; back.push({ type: 'add', oldLine: null, newLine: y + 1, text: b[y] }); }
      else { x--; back.push({ type: 'del', oldLine: x + 1, newLine: null, text: a[x] }); }
    }
    while (x > 0 && y > 0) { x--; y--; back.push({ type: 'ctx', oldLine: x + 1, newLine: y + 1, text: a[x] }); }
    for (let i = back.length - 1; i >= 0; i--) all.push(back[i]);

    // Keep +/- 3 lines of context around changes
    const keep = new Uint8Array(all.length);
    for (let k = 0; k < all.length; k++) {
      if (all[k].type !== 'ctx') {
        for (let c = Math.max(0, k - 3); c <= Math.min(all.length - 1, k + 3); c++) keep[c] = 1;
      }
    }
    return all.filter((_, idx) => keep[idx]);
  }

  function quoteIntoPrompt(snippet) {
    switchTab('chat');
    const box = $('prompt-input');
    const before = box.value && box.value.replace(/\n*$/, '\n\n');
    box.value = before + snippet.replace(/\n*$/, '\n\n');
    saveDraft(box.value);
    fitPrompt();
    box.focus();
  }

  const preview = $('quote-preview');
  let suggestion = '';

  function clearSuggestion() {
    suggestion = '';
    preview.classList.add('hidden');
    $('quote-text').textContent = '';
  }

  document.addEventListener('selectionchange', () => {
    const sel = document.getSelection();
    if (shell.view?.selected()) return;
    if (!sel?.rangeCount || sel.isCollapsed || document.activeElement.matches('textarea, input')) {
      return clearSuggestion();
    }
    const node = sel.getRangeAt(0).commonAncestorContainer;
    const el = node.nodeType === 1 ? node : node.parentElement;
    if (!el?.closest('#transcript, #review-diff, #prs-list, #shell-out') ||
        el.closest('button, select, input, textarea')) return clearSuggestion();
    const text = sel.toString();
    if (!text.trim()) return clearSuggestion();

    const path = el.closest('#review-diff') && state.selectedReviewFile;
    if (path || el.closest('pre, code, [class*="diff"]')) {
      let width = 3;
      for (const [run] of text.matchAll(/`{3,}/g)) width = Math.max(width, run.length + 1);
      const fence = '`'.repeat(width);
      suggestion = (path ? `[${path}]\n` : '') + `${fence}\n${text}\n${fence}`;
    } else {
      suggestion = text.trim().split('\n').map(line => `> ${line}`).join('\n');
    }
    $('quote-text').textContent = text.trim();
    preview.classList.remove('hidden');
  });

  function resolveSuggestion(accept) {
    const snippet = suggestion;
    shell.view?.clearSelection();
    clearSuggestion();
    document.getSelection().removeAllRanges();
    if (accept && snippet) quoteIntoPrompt(snippet);
  }

  // Keep the native selection until the click, including on touch screens.
  preview.onpointerdown = (e) => e.preventDefault();
  $('quote-accept').onclick = () => resolveSuggestion(true);
  $('quote-dismiss').onclick = () => resolveSuggestion(false);
  document.addEventListener('keydown', (e) => {
    if (!suggestion || e.defaultPrevented || e.isComposing || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
    if (e.key !== 'Tab' && e.key !== 'Escape') return;
    e.preventDefault();
    resolveSuggestion(e.key === 'Tab');
  });

  async function refreshTop() {
    try {
      const res = await rpc('dev/top');
      const others = await Promise.all(Object.keys(peer.roots).map((host) =>
        rpc('dev/top', { host }).catch(() => ({ roots: [] }))));
      const list = $('top-list');
      list.innerHTML = '';
      const roots = (res.roots || []).concat(...others.map((o) => o.roots || []));
      if (!roots.length) {
        list.innerHTML = '<div class="empty-state">No active sessions right now.</div>';
        return;
      }
      for (const r of roots) {
        const entries = [r, ...(r.sessions || [])];
        for (const s of entries) {
          if (!s.agent && s.state !== 'working') continue;
          const card = document.createElement('div');
          card.className = 'top-card';
          const rssMb = s.rss ? ` · ${Math.round(s.rss / 1048576)} MB` : '';
          const cpu = s.cpu !== undefined ? ` · CPU ${s.cpu}%` : '';
          card.innerHTML = `
            <div style="font-weight:600">${escapeHtml(labelOf(r.root, basename(r.root)))} / ${escapeHtml(s.session || 'main')} <span class="muted">(${escapeHtml(sessionAgent(r.root, s))})</span></div>
            <div class="muted" style="font-size:12px;margin-top:4px">${escapeHtml(s.state || 'idle')}${cpu}${rssMb}</div>
          `;
          list.appendChild(card);
        }
      }
    } catch (e) {
      showToast(e.message);
    }
  }

  // PRs tab: the PRs of the workspace's trees, each with its checks, what was said of it and
  // what can be done to it. What changes GitHub is asked about first.
  // `cache` holds what GitHub last said of each PR opened, shown at once when it is opened again.
  const prs = { open: null, all: false, cache: new Map() };

  function workspacePrs() {
    const ws = state.workspaces.find((w) => w.home === state.activeRoot);
    const host = hostOf(state.activeRoot);
    const out = [];
    for (const t of (ws && ws.trees) || []) {
      for (const l of t.stack || []) {
        if (!l.pr) continue;
        out.push({
          key: `${t.path}#${l.pr}`,
          root: qualify(host, t.path),
          repo: t.repo,
          number: l.pr,
          branch: l.branch,
          base: l.base,
          state: l.state,
          draft: l.draft,
          // Its review is written in its tree: only the PR checked out there has one.
          own: l.branch === t.branch,
          // Where its files are read: its tree, else its review checkout once there is one.
          files: l.branch === t.branch ? qualify(host, t.path) : (l.checkout ? qualify(host, l.checkout) : null),
        });
      }
    }
    return out;
  }

  function prParams(pr, more) {
    return { root: pr.root, number: pr.number, repo: pr.repo, ...more };
  }

  async function reloadWorkspaces() {
    const host = hostOf(state.activeRoot);
    const res = await rpc('dev/workspaces', host ? { host } : {}).catch(() => null);
    if (!res) return;
    if (host) {
      peer.workspaces[host] = (res.workspaces || []).map((w) => ({ ...w, home: qualify(host, w.home) }));
    } else {
      localWorkspaces = res.workspaces || [];
    }
    mergeLists();
  }

  const CHECK_MARKS = { passed: '✓', failed: '✗', running: '◌', skipped: '–', cancelled: '✗' };

  function checkClass(state) {
    if (state === 'passed') return 'pr-ok';
    if (state === 'failed' || state === 'cancelled') return 'pr-bad';
    if (state === 'running') return 'pr-run';
    return 'muted';
  }

  function when(at) {
    return at ? String(at).replace('T', ' ').replace(/:\d\dZ$/, '') : '';
  }

  function renderPrs() {
    const list = $('prs-list');
    const all = workspacePrs();
    list.innerHTML = '';
    if (!state.activeRoot) {
      list.innerHTML = '<div class="empty-state">Pick a workspace first.</div>';
      return;
    }
    if (!all.length) {
      list.innerHTML = '<div class="empty-state">No pull request in this workspace.</div>';
      return;
    }
    for (const pr of all) {
      const card = document.createElement('div');
      card.className = 'top-card pr-card';
      card.dataset.key = pr.key;
      const what = prWhat(pr);
      const head = document.createElement('button');
      head.className = 'pr-head';
      head.innerHTML = `
        <span class="pr-number">#${pr.number}</span>
        <span class="pr-branch mono">${escapeHtml(pr.branch)} → ${escapeHtml(pr.base || 'default')}</span>
        <span class="pr-state pr-state-${escapeHtml(what)}">${escapeHtml(what)}</span>`;
      head.onclick = () => {
        prs.open = prs.open === pr.key ? null : pr.key;
        prs.all = false;
        renderPrs();
      };
      card.appendChild(head);
      if (prs.open === pr.key) {
        const body = document.createElement('div');
        body.className = 'pr-body';
        body.innerHTML = '<div class="muted">Loading…</div>';
        card.appendChild(body);
        loadPr(pr, body);
      }
      list.appendChild(card);
    }
  }

  // Draft, open, merged or closed: as GitHub last said when the PR was opened here, else as the
  // workspace has it.
  function prWhat(pr) {
    const checks = (prs.cache.get(pr.key) || {}).checks;
    if (checks && !checks.error && checks.state) {
      return checks.draft && checks.state === 'OPEN' ? 'draft' : checks.state.toLowerCase();
    }
    return pr.draft ? 'draft' : (pr.state || '').toLowerCase();
  }

  // Text typed in a reply, which painting the PR anew would lose.
  function prTyped() {
    return [...$('prs-list').querySelectorAll('textarea')].some((t) => t.value.trim());
  }

  // Asks GitHub about the PR and keeps each answer as it comes; one that differs from what was
  // known is shown: in the PR's tag, and in the PR if it is the open one.
  function fetchPr(pr) {
    const data = prs.cache.get(pr.key) || {};
    prs.cache.set(pr.key, data);
    const failed = (e) => ({ error: e.message });
    const take = (name) => (value) => {
      const same = JSON.stringify(data[name]) === JSON.stringify(value);
      data[name] = value;
      if (same) return;
      for (const card of $('prs-list').querySelectorAll('.pr-card')) {
        if (card.dataset.key !== pr.key) continue;
        const tag = card.querySelector('.pr-state');
        tag.textContent = prWhat(pr);
        tag.className = `pr-state pr-state-${prWhat(pr)}`;
        const body = card.querySelector('.pr-body');
        if (body && prs.open === pr.key && !prTyped()) paintPr(pr, body, data);
      }
    };
    return Promise.all([
      rpc('dev/pr/checks', prParams(pr)).catch(failed).then(take('checks')),
      rpc('dev/pr/describe', prParams(pr)).catch(failed).then(take('said')),
      pr.own ? rpc('dev/pr/pending', { root: pr.root }).catch(() => null).then(take('pending')) : null,
    ]);
  }

  // Shows the PR as last known, then as GitHub has it now.
  function loadPr(pr, body) {
    const data = prs.cache.get(pr.key);
    if (data && (data.checks || data.said)) paintPr(pr, body, data);
    return fetchPr(pr);
  }

  function paintPr(pr, body, data) {
    const { checks, said, pending } = data;
    body.innerHTML = '';
    const add = (cls, html) => {
      const el = document.createElement('div');
      el.className = cls;
      el.innerHTML = html;
      body.appendChild(el);
      return el;
    };
    const again = () => loadPr(pr, body);
    // An action of the PR: asked about first when it changes GitHub.
    const act = (label, cls, question, method, params, done) => {
      const b = document.createElement('button');
      b.className = `btn compact ${cls}`;
      b.textContent = label;
      b.onclick = async () => {
        if (question && !window.confirm(question)) return;
        b.disabled = true;
        try {
          const res = await rpc(method, params);
          showToast(done(res));
          await reloadWorkspaces();
          if (prs.open === pr.key && body.isConnected) again();
        } catch (e) {
          showToast(e.message);
          b.disabled = false;
        }
      };
      return b;
    };

    if (!said) {
      add('muted', 'Loading…');
    } else if (said.error) {
      add('pr-error', escapeHtml(said.error));
    } else {
      add('pr-title', `${escapeHtml(said.title || '')}
        <div class="muted pr-meta">${escapeHtml(said.author || '')} · ${escapeHtml(when(said.created))} ·
        ${said.additions == null ? '' : `<span class="pr-ok">+${Number(said.additions)}</span>/<span class="pr-bad">-${Number(said.deletions)}</span> ·`}
        <a href="${escapeHtml(said.url || '#')}" target="_blank" rel="noopener">GitHub ↗</a></div>`);
    }

    const open = checks && !checks.error && checks.state === 'OPEN';
    if (!checks) {
      add('muted', 'Loading the checks…');
    } else if (checks.error) {
      add('pr-error', escapeHtml(checks.error));
    } else {
      const list = checks.checks || [];
      const count = (s) => list.filter((c) => c.state === s).length;
      const bad = count('failed') + count('cancelled');
      const merge = checks.merge || {};
      const review = (checks.review || '').toLowerCase().replace(/_/g, ' ');
      // GitHub merges a PR of a stack with those under it.
      const k = checks.stack;
      const under = k && k.position > 1;
      const stackNote = k ? ` · stack #${Number(k.number)}` : '';
      add('pr-merge', `<span class="${merge.ready ? 'pr-ok' : 'muted'}">${merge.ready ? 'ready to merge' : escapeHtml(merge.why || '')}</span>${review ? ` · ${escapeHtml(review)}` : ''}${stackNote}`);

      const actions = add('pr-actions', '');
      if (bad > 0) {
        actions.appendChild(act('Rerun failed', '', null, 'dev/pr/rerun', prParams(pr),
          (r) => (r.runs ? `Failed jobs run again in ${r.runs} run${r.runs === 1 ? '' : 's'}` : 'No failed job of GitHub Actions to run again')));
      }
      const waiting = (checks.awaiting || []).length;
      if (waiting > 0) {
        actions.appendChild(act(`Approve ${waiting} workflow${waiting === 1 ? '' : 's'}`, '',
          `Let the workflows of #${pr.number} that await approval run?`,
          'dev/pr/approveRuns', prParams(pr, { confirm: true }), (r) => `${r.runs || 0} approved`));
      }
      if (open) {
        const ready = !checks.draft;
        actions.appendChild(act(ready ? 'Back to draft' : 'Ready for review', '',
          ready ? `Make #${pr.number} a draft again?` : `Mark #${pr.number} ready for review?`,
          'dev/pr/ready', prParams(pr, { ready: !ready, confirm: true }),
          () => (ready ? 'A draft again' : 'Ready for review')));
        // GitHub merges no draft.
        if (ready) actions.appendChild(act('Merge', 'success', under ? `Merge #${pr.number} and the PRs under it in stack #${Number(k.number)}?` : `Merge #${pr.number} into ${pr.base || 'its base'}?`,
          'dev/pr/merge', prParams(pr, { confirm: true }),
          (r) => (r.merged ? `Merged (${r.method})` : `Not merged yet: ${r.status || 'waiting'}`)));
        if (pr.own) actions.appendChild(act('Pull', '', null, 'dev/pr/sync', { root: pr.root },
          (r) => ({ current: 'At the head GitHub has', ahead: 'This tree is ahead of GitHub', forwarded: `Took ${r.commits} commit${r.commits === 1 ? '' : 's'}`, diverged: 'Diverged from GitHub: sync it from the editor', reset: 'Follows its head on GitHub, rewritten there' }[r.state] || String(r.state))));
      }

      const summary = ['failed', 'running', 'passed', 'skipped']
        .map((s) => [s, s === 'failed' ? bad : count(s)])
        .filter(([, n]) => n > 0)
        .map(([s, n]) => `<span class="${checkClass(s)}">${CHECK_MARKS[s]} ${n}</span>`)
        .join(' ');
      const shown = prs.all ? list : list.filter((c) => c.state !== 'passed' && c.state !== 'skipped');
      const box = add('pr-checks', `<div class="pr-checks-head"><span class="pr-counts">${summary || '<span class="muted">no checks</span>'}</span>
        ${list.length > shown.length || prs.all ? `<button class="chip-btn pr-all">${prs.all ? 'failed and running only' : 'show all'}</button>` : ''}</div>`);
      const toggle = box.querySelector('.pr-all');
      if (toggle) {
        toggle.onclick = () => {
          prs.all = !prs.all;
          paintPr(pr, body, data);
        };
      }
      for (const c of shown) {
        const row = document.createElement('button');
        row.className = 'pr-check';
        row.innerHTML = `<span class="${checkClass(c.state)}">${CHECK_MARKS[c.state] || '·'}</span>
          <span class="pr-check-name">${escapeHtml(c.workflow ? `${c.workflow} / ${c.name}` : c.name)}</span>`;
        row.onclick = () => showCheckLog(pr, c, row);
        box.appendChild(row);
      }
    }

    if (said && !said.error) {
      if (said.body) add('pr-text', renderMarkdownLite(said.body));
      for (const entry of said.entries || []) renderPrEntry(pr, entry, body, again);
      if (said.truncated) add('muted', 'GitHub has more than is shown here.');
      body.appendChild(prFiles(pr));
    }

    const waiting = pending && (pending.comments || []).length;
    if (pr.own && (open || waiting)) {
      const bar = add('pr-actions pr-submit', `<span class="muted">${waiting ? `${waiting} repl${waiting === 1 ? 'y' : 'ies'} not submitted` : 'Your review'}</span>`);
      const submit = (label, cls, event, question) => act(label, cls, question, 'dev/pr/submit',
        { root: pr.root, event, confirm: true }, () => 'Review submitted');
      if (waiting) bar.appendChild(submit('Submit replies', 'primary', 'COMMENT', `Post your ${waiting} repl${waiting === 1 ? 'y' : 'ies'} on #${pr.number}?`));
      if (open) bar.appendChild(submit('Approve', 'success', 'APPROVE', `Approve #${pr.number}?`));
    }
  }

  function renderPrEntry(pr, entry, body, again) {
    const el = document.createElement('div');
    el.className = 'pr-entry';
    if (entry.kind === 'thread') {
      renderPrThread(pr, entry, el, again);
    } else {
      const state = entry.kind === 'review' && entry.state ? ` · ${entry.state.toLowerCase().replace(/_/g, ' ')}` : '';
      el.innerHTML = `<div class="pr-who"><b>${escapeHtml(entry.author || '')}</b><span class="muted">${escapeHtml(state)} · ${escapeHtml(when(entry.at))}</span></div>
        ${entry.body ? `<div class="pr-text">${renderMarkdownLite(entry.body)}</div>` : ''}`;
      for (const thread of entry.threads || []) {
        const inner = document.createElement('div');
        renderPrThread(pr, thread, inner, again);
        el.appendChild(inner);
      }
    }
    body.appendChild(el);
  }

  function renderPrThread(pr, thread, el, again) {
    el.classList.add('pr-thread');
    if (thread.resolved) el.classList.add('pr-resolved');
    const marks = [thread.resolved ? 'resolved' : '', thread.outdated ? 'outdated' : ''].filter(Boolean).join(' · ');
    const head = document.createElement('button');
    head.className = 'pr-thread-head mono';
    head.innerHTML = `${escapeHtml(thread.path || '')}${thread.line ? `:${thread.line}` : ''}
      <span class="muted">${escapeHtml(marks)}</span>`;
    const inside = document.createElement('div');
    inside.className = thread.resolved ? 'hidden' : '';
    head.onclick = () => inside.classList.toggle('hidden');
    const hunk = (thread.hunk || []).map((l) => {
      const cls = l.startsWith('+') ? 'pr-add' : l.startsWith('-') ? 'pr-del' : '';
      return `<div class="${cls}">${escapeHtml(l) || ' '}</div>`;
    }).join('');
    inside.innerHTML = `${hunk ? `<div class="pr-hunk mono">${hunk}</div>` : ''}${(thread.comments || []).map((c) => `
      <div class="pr-comment"><div class="pr-who"><b>${escapeHtml(c.author || '')}</b><span class="muted"> · ${escapeHtml(when(c.at))}</span></div>
      <div class="pr-text">${renderMarkdownLite(c.body || '')}</div></div>`).join('')}`;
    if (pr.own && thread.id) {
      const row = document.createElement('div');
      row.className = 'pr-reply';
      const box = document.createElement('textarea');
      box.rows = 2;
      box.placeholder = 'Reply (posted when you submit)…';
      const send = document.createElement('button');
      send.className = 'btn compact';
      send.textContent = 'Reply';
      send.onclick = async () => {
        const text = box.value.trim();
        if (!text) return;
        send.disabled = true;
        try {
          await rpc('dev/pr/reply', { root: pr.root, thread: thread.id, body: text });
          showToast('Reply kept: submit it below');
          again();
        } catch (e) {
          showToast(e.message);
          send.disabled = false;
        }
      };
      const resolve = document.createElement('button');
      resolve.className = 'btn compact';
      resolve.textContent = thread.resolved ? 'Unresolve' : 'Resolve';
      resolve.onclick = async () => {
        if (!window.confirm(`${thread.resolved ? 'Unresolve' : 'Resolve'} this thread on GitHub?`)) return;
        try {
          await rpc('dev/pr/resolve', { root: pr.root, thread: thread.id, resolved: !thread.resolved, confirm: true });
          again();
        } catch (e) {
          showToast(e.message);
        }
      };
      row.append(box, send, resolve);
      inside.appendChild(row);
    }
    el.append(head, inside);
  }

  // The files of a PR and their diffs, hunk by hunk, each with a button that quotes it in the
  // prompt. What was opened stays so while the PR is painted again: `prs.files` by PR.
  function prFiles(pr) {
    if (!prs.files) prs.files = new Map();
    if (!prs.files.has(pr.key)) prs.files.set(pr.key, { open: false, list: null, error: null, shown: new Map() });
    const st = prs.files.get(pr.key);
    const el = document.createElement('div');
    el.className = 'pr-files';
    const paint = () => {
      el.innerHTML = '';
      const head = document.createElement('button');
      head.className = 'pr-files-head';
      head.textContent = `${st.open ? '▾' : '▸'} Files${st.list ? ` (${st.list.length})` : ''}`;
      head.onclick = () => {
        st.open = !st.open;
        paint();
        if (st.open && !st.list) load();
      };
      el.appendChild(head);
      if (!st.open) return;
      if (st.error) {
        const e = document.createElement('div');
        e.className = 'pr-error';
        e.textContent = st.error;
        el.appendChild(e);
        return;
      }
      if (!st.list) {
        const l = document.createElement('div');
        l.className = 'muted';
        l.textContent = 'Loading…';
        el.appendChild(l);
        return;
      }
      if (!st.list.length) {
        const l = document.createElement('div');
        l.className = 'muted';
        l.textContent = 'No file left to look at: all are marked viewed in the editor.';
        el.appendChild(l);
      }
      for (const f of st.list) {
        const row = document.createElement('button');
        row.className = 'pr-file';
        const open = st.shown.has(f.path);
        row.innerHTML = `<span class="mono">${open ? '▾' : '▸'} ${escapeHtml(f.path)}</span>
          <span class="muted">${f.status && f.status !== 'modified' ? `${escapeHtml(f.status)} · ` : ''}${f.hunks || 1}h</span>`;
        row.onclick = async () => {
          if (st.shown.has(f.path)) {
            st.shown.delete(f.path);
            return paint();
          }
          st.shown.set(f.path, null);
          paint();
          try {
            st.shown.set(f.path, await rpc('dev/pr/reviewFile', { root: st.root, path: f.path, fresh: false }));
          } catch (e) {
            st.shown.set(f.path, { failed: e.message });
          }
          if (st.shown.has(f.path)) paint();
        };
        el.appendChild(row);
        if (open) el.appendChild(prFileDiff(pr, f.path, st.shown.get(f.path)));
      }
    };
    const load = async () => {
      try {
        if (!st.root) {
          st.root = pr.files;
          if (!st.root) {
            // Not checked out in a tree: its review checkout, made by the daemon when asked.
            const host = hostOf(pr.root);
            const res = await rpc('dev/pr/checkout', { repo: pr.repo, number: pr.number, ...(host ? { host } : {}) });
            st.root = qualify(host, res.path);
          }
        }
        const res = await rpc('dev/pr/review', { root: st.root });
        st.list = res.files || [];
        st.error = null;
      } catch (e) {
        st.error = e.message;
      }
      if (el.isConnected) paint();
    };
    paint();
    if (st.open && !st.list && !st.error) load();
    return el;
  }

  function prFileDiff(pr, path, res) {
    const box = document.createElement('div');
    box.className = 'pr-diff mono';
    if (!res) {
      box.textContent = 'Loading…';
      return box;
    }
    if (res.failed || (res.before === null && res.after === null)) {
      box.textContent = res.failed || `Not shown: ${res.skipped || 'binary or too large'}.`;
      return box;
    }
    const rows = computeSimpleDiff(res.before ? res.before.split('\n') : [], res.after ? res.after.split('\n') : []);
    for (const hunk of hunksOf(rows)) {
      const lines = hunk.map((r) => r.newLine || r.oldLine);
      const from = lines[0], to = lines[lines.length - 1];
      const head = document.createElement('div');
      head.className = 'pr-hunk-head';
      const where = document.createElement('span');
      where.className = 'muted';
      where.textContent = `L${from}-${to}`;
      const ask = document.createElement('button');
      ask.className = 'btn compact';
      ask.textContent = 'Ask';
      ask.onclick = () => {
        const text = hunk.map((r) => `${r.type === 'add' ? '+' : r.type === 'del' ? '-' : ' '}${r.text}`).join('\n');
        quoteIntoPrompt(`[${path} hunk L${from}-${to} · PR #${pr.number}]\n\`\`\`diff\n${text}\n\`\`\`\n`);
      };
      head.append(where, ask);
      box.appendChild(head);
      for (const r of hunk) {
        const div = document.createElement('div');
        div.className = `diff-row ${r.type === 'add' ? 'diff-add' : r.type === 'del' ? 'diff-del' : ''}`;
        const prefix = r.type === 'add' ? '+' : r.type === 'del' ? '-' : ' ';
        div.innerHTML = `<span class="diff-ln">${r.newLine || r.oldLine || ''}</span><span>${prefix} ${escapeHtml(r.text)}</span>`;
        box.appendChild(div);
      }
    }
    if (!box.children.length) box.textContent = 'No difference.';
    return box;
  }

  async function showCheckLog(pr, check, row) {
    const next = row.nextElementSibling;
    if (next && next.classList.contains('pr-log')) {
      next.remove();
      return;
    }
    const box = document.createElement('div');
    box.className = 'pr-log mono';
    row.after(box);
    if (!check.job) {
      box.innerHTML = `<a href="${escapeHtml(check.url || '#')}" target="_blank" rel="noopener">Open the check ↗</a>`;
      return;
    }
    box.textContent = 'Loading…';
    try {
      const res = await rpc('dev/pr/checkLog', { root: pr.root, job: check.job, repo: pr.repo });
      const steps = (res.steps || []).map((s) => {
        const state = s.state || s.conclusion || s.status || '';
        return `<div class="${checkClass(state)}">${CHECK_MARKS[state] || '·'} ${escapeHtml(s.name || '')}</div>`;
      }).join('');
      const log = res.log
        ? `<pre>${res.log.cut ? '…\n' : ''}${escapeHtml((res.log.lines || []).join('\n'))}</pre>`
        : '';
      box.innerHTML = `${steps}${log}<a href="${escapeHtml(res.url || check.url || '#')}" target="_blank" rel="noopener">Open the job ↗</a>`;
    } catch (e) {
      box.textContent = e.message;
    }
  }

  // How many PRs are asked about before any is opened, so that opening one shows it at once.
  const PRS_AHEAD = 8;

  // Shows the PRs anew if the workspace's list of them changed and no reply is being typed.
  function prsChanged(before) {
    if ($('tab-prs').classList.contains('hidden') || prTyped()) return;
    if (JSON.stringify(workspacePrs()) !== before) renderPrs();
  }

  // The daemon asks GitHub for the PRs only while a client wants them: asking here is what has it
  // learn that one was merged or closed elsewhere.
  async function refreshPrs() {
    renderPrs();
    for (const pr of workspacePrs().slice(0, PRS_AHEAD)) {
      if (pr.key !== prs.open) fetchPr(pr);
    }
    const before = JSON.stringify(workspacePrs());
    const host = hostOf(state.activeRoot);
    await rpc('dev/prs', { refresh: true, ...(host ? { host } : {}) }).catch(() => null);
    await reloadWorkspaces();
    prsChanged(before);
  }

  function switchTab(tabName) {
    shell.view?.clearSelection();
    clearSuggestion();
    if (tabName === 'chat') $('composer').prepend(preview);
    else document.querySelector('.main-pane').append(preview);
    document.querySelectorAll('.tab').forEach((b) => b.classList.toggle('active', b.dataset.tab === tabName));
    $('tab-chat').classList.toggle('hidden', tabName !== 'chat');
    $('tab-review').classList.toggle('hidden', tabName !== 'review');
    $('tab-top').classList.toggle('hidden', tabName !== 'top');
    $('tab-prs').classList.toggle('hidden', tabName !== 'prs');
    $('tab-shell').classList.toggle('hidden', tabName !== 'shell');
    if (tabName === 'chat') markSeen();
    if (tabName === 'shell') return showShell();
    if (tabName === 'prs') {
      refreshPrs();
    } else if (tabName === 'review') {
      updateReviewBadge().then(renderReviewList);
    } else if (tabName === 'top') {
      refreshTop();
    }
  }

  const shell = { host: '', root: null, view: null, ended: false };

  function shellParams() {
    const owner = hostOf(shell.root) || '';
    let workspace = shell.root || '';
    if (owner && owner === shell.host) workspace = workspace.slice(('dev://' + owner).length);
    else if (!owner && shell.host && workspace) workspace = 'dev://' + location.host + workspace;
    return shell.host ? { host: shell.host, workspace } : { workspace };
  }

  async function showShell() {
    const sel = $('shell-host');
    const hosts = [''].concat(peer.hosts);
    if (shell.root !== state.activeRoot) {
      shell.root = state.activeRoot;
      shell.host = hostOf(shell.root) || '';
      shell.ended = false;
    }
    if (!hosts.includes(shell.host)) {
      shell.host = '';
      shell.ended = false;
    }
    sel.replaceChildren(...hosts.map(host => new Option(host || 'this host', host)));
    sel.value = shell.host;
    try {
      const { createTerminal } = await import('/terminal.mjs');
      if ($('tab-shell').classList.contains('hidden')) return;
      shell.view ??= createTerminal($('shell-out'), rpc, (text) => {
        if (!text) return clearSuggestion();
        suggestion = `\`\`\`\n${text}\n\`\`\``;
        $('quote-text').textContent = text;
        preview.classList.remove('hidden');
      });
      if (!shell.ended) shell.view.open(shellParams());
    } catch (e) {
      $('btn-shell-end').disabled = false;
      $('btn-shell-end').textContent = 'Retry';
      showToast(e.message);
    }
  }

  $('shell-host').onchange = () => {
    shell.host = $('shell-host').value;
    shell.ended = false;
    shell.view?.open(shellParams());
  };
  $('btn-shell-end').onclick = async () => {
    if (!shell.view?.running) {
      shell.ended = false;
      return showShell();
    }
    await rpc('dev/shell/close', shellParams()).catch((e) => showToast(e.message));
  };
  $('btn-restart-daemon').onclick = async () => {
    const whose = shell.host ? `the daemon of ${shell.host}` : "this host's daemon";
    if (!confirm(`Restart ${whose}? It stops its agents.`)) return;
    try {
      await rpc('dev/restart', shellParams());
    } catch (e) {
      if (!/at work/.test(e.message) || !confirm(`${e.message}\n\nRestart anyway?`)) return showToast(e.message);
      await rpc('dev/restart', shellParams({ force: true })).catch((err) => showToast(err.message));
    }
    showToast(`${whose} starts again`);
  };

  let frameTimer;
  function playBuddy(buddy) {
    clearTimeout(frameTimer);
    const canvas = $('hippo-buddy');
    canvas.classList.toggle('hidden', !buddy);
    $('hippo-line').querySelector('svg').classList.toggle('hidden', !!buddy);
    if (!buddy) return;
    const ctx = canvas.getContext('2d');
    const reduced = matchMedia('(prefers-reduced-motion: reduce)').matches;
    function draw(index) {
      const frame = buddy.frames[index];
      ctx.clearRect(0, 0, 10, 6);
      frame.pixels.forEach((row, y) => {
        for (let x = 0; x < row.length; x++) {
          const color = buddy.palette[row[x]];
          if (!color) continue;
          ctx.fillStyle = color;
          ctx.fillRect(x, y, 1, 1);
        }
      });
      if (!reduced && index + 1 < buddy.frames.length) {
        frameTimer = setTimeout(() => draw(index + 1), frame.duration_ms);
      }
    }
    draw(0);
  }

  function legacyHippo(line) {
    const parts = line.replace(/^🦛\s*/, '').split(' · ');
    const count = parts.at(-1)?.endsWith(' memories') ? parts.pop() : '';
    const review = parts.at(-1)?.startsWith('✎ ') ? parts.pop().split(' — ')[0] : '';
    const backup = parts.pop() || '';
    return { count, review, backup, activity: parts.join(' · '), safe: backup === '✓ backed up',
      warning: backup.startsWith('⚠') || backup.startsWith('✗') };
  }

  function renderHippo(result, host) {
    const data = result?.status;
    const hidden = !data && !result?.line;
    $('hippo-status').classList.toggle('hidden', hidden);
    $('hippo-line').classList.toggle('hidden', hidden);
    playBuddy(data?.buddy);
    if (hidden) return;
    const { count, review, backup, activity, safe, warning } = data ? {
      count: data.count + ' memories',
      review: data.review ? '✎ ' + data.review + ' to review' : '',
      backup: data.backup_text,
      activity: data.activity ? [data.buddy.name, data.activity.text, data.activity.age].filter(Boolean).join(' ') : '',
      safe: data.backup === 'safe',
      warning: ['failed', 'conflict', 'local_only'].includes(data.backup),
    } : legacyHippo(result.line);
    $('hippo-title').textContent = host ? '🦛 Hippo · ' + host : '🦛 Hippo';
    $('hippo-backup').textContent = backup;
    $('hippo-backup').classList.toggle('safe', safe);
    $('hippo-counts').textContent = [count, review].filter(Boolean).join(' · ');
    $('hippo-activity').textContent = $('hippo-activity').title = activity;
    $('hippo-line').classList.toggle('warning', warning);
    $('hippo-summary').textContent = warning ? backup.split(' — ')[0] : activity || backup;
    $('hippo-review').textContent = review.replace(/^✎ /, '');
  }

  const hippoViews = new Set();
  let hippoTimer;
  let hippoRequest = 0;
  async function refreshHippo() {
    clearTimeout(hippoTimer);
    const request = ++hippoRequest;
    if (!hippoViews.size || document.hidden || state.ws?.readyState !== WebSocket.OPEN) {
      return renderHippo(null);
    }
    const host = hostOf(state.activeRoot);
    const result = await rpc('dev/hippo/status', host ? { host } : {}).catch(() => null);
    if (request !== hippoRequest) return;
    renderHippo(result, host);
    if (!result || result.status || result.line) {
      // Hippo's activity reactions last six seconds.
      const visibleBuddy = result?.status?.buddy && $('hippo-buddy').getClientRects().length;
      hippoTimer = setTimeout(refreshHippo, visibleBuddy ? 3000 : 15000);
    }
  }
  const hippoObserver = new IntersectionObserver(entries => {
    for (const entry of entries) {
      if (entry.isIntersecting) hippoViews.add(entry.target);
      else hippoViews.delete(entry.target);
    }
    refreshHippo();
  });
  hippoObserver.observe($('sidebar'));
  hippoObserver.observe($('tab-chat'));
  document.addEventListener('visibilitychange', refreshHippo);

  function closeMobileSidebar() {
    $('sidebar').classList.remove('open');
    $('backdrop').classList.add('hidden');
  }

  // Event bindings
  $('auth-form').onsubmit = async (e) => {
    e.preventDefault();
    const token = $('auth-token').value.trim();
    if (!token) return;
    const r = await postJson('/api/auth', { token });
    if (r.ok) {
      $('auth-token').value = '';
      enterApp();
    } else {
      showAuthScreen((r.data && r.data.error) || 'Invalid token');
    }
  };

  $('menu-btn').onclick = () => {
    $('sidebar').classList.add('open');
    $('backdrop').classList.remove('hidden');
  };
  $('sidebar-close').onclick = closeMobileSidebar;
  $('backdrop').onclick = closeMobileSidebar;

  document.querySelectorAll('.tab').forEach((btn) => {
    btn.onclick = () => switchTab(btn.dataset.tab);
  });

  // A run of actions shows its last ones; the chip shows them all.
  $('btn-actions').onclick = () => {
    const all = $('transcript').classList.toggle('all-actions');
    $('btn-actions').textContent = all ? 'Show recent actions' : 'Show all actions';
  };

  let transcriptHeight;
  $('transcript').addEventListener('scroll', () => {
    const el = $('transcript');
    // A resize can emit scroll before ResizeObserver restores the bottom position.
    if (state.atBottom && el.clientHeight !== transcriptHeight) return;
    const dist = el.scrollHeight - el.scrollTop - el.clientHeight;
    state.atBottom = dist < 36;
    if (state.atBottom) state.unseenOutput = false;
    updateFollowPill();
  });

  $('follow-pill').onmousedown = e => e.preventDefault();
  $('follow-pill').onclick = () => scrollToBottom(false);

  // The software keyboard can shrink the visual viewport without changing 100dvh.
  if (window.visualViewport) {
    const viewport = window.visualViewport;
    const app = document.getElementById('app');
    const sync = () => {
      // iOS can clip a standalone app below the visual viewport even with viewport-fit=cover.
      app.style.setProperty('--visible-height', viewport.height + 'px');
      app.style.setProperty('--visible-top', viewport.offsetTop + 'px');
      app.classList.toggle('keyboard-open', window.innerHeight - viewport.height > 100);
    };
    viewport.addEventListener('resize', sync);
    viewport.addEventListener('scroll', sync);
    window.addEventListener('pageshow', sync);
    sync();
  }

  const promptBox = $('prompt-input');
  document.addEventListener('pointerdown', (e) => {
    if (document.activeElement === promptBox && !e.target.closest('#composer')) promptBox.blur();
  });
  // Draft bytes stay on this device until Send. Only opaque session references
  // travel through the text queue, so editing and merging keep the same images.
  const imagePattern = /^\[dev-image:([A-Za-z0-9_-]{43})\]$/gm;
  const imageLabel = text => (text || '').replace(imagePattern, '📷 Image');
  const imageKey = (root, session) => 'dev:images:' + draftKey(root, session);
  const localImages = new Map();
  const preparing = new Set();
  const uploading = new Set();
  let db;
  async function imageStore(method, ...args) {
    db ||= new Promise((resolve, reject) => {
      const open = indexedDB.open('dev-image-drafts', 1);
      open.onupgradeneeded = () => open.result.createObjectStore('images');
      open.onsuccess = () => resolve(open.result);
      open.onerror = () => reject(open.error);
    });
    const database = await db;
    return new Promise((resolve, reject) => {
      const tx = database.transaction('images', method === 'get' ? 'readonly' : 'readwrite');
      const request = tx.objectStore('images')[method](...args);
      tx.oncomplete = () => resolve(request.result);
      tx.onabort = () => reject(tx.error);
    });
  }

  function draftImages(key) {
    if (!localImages.has(key)) {
      let ids = [];
      try { ids = JSON.parse(localStorage.getItem(key) || '[]'); } catch (_) {}
      localImages.set(key, ids);
    }
    return localImages.get(key);
  }

  function setImages(key, ids) {
    localImages.set(key, ids);
    try {
      if (ids.length) localStorage.setItem(key, JSON.stringify(ids));
      else localStorage.removeItem(key);
    } catch (_) { showToast('Image draft only available in this tab'); }
    if (!uploading.has(key) && key === imageKey(state.activeRoot, state.activeSession)) renderImages();
  }

  async function readImage(id, root, session, artifact = false) {
    if (id.startsWith('local:')) {
      const url = await imageStore('get', id);
      if (!url) throw new Error('Image draft missing. Please reattach it.');
      return url;
    }
    const { mime, data } = await rpc('dev/image/get', { root, session, id, artifact });
    return 'data:' + mime + ';base64,' + data;
  }

  const viewer = $('image-view');
  const photo = $('image-full');
  const fingers = new Map();
  let scale = 1, panX = 0, panY = 0, tap = null, lastTap = null;

  // Keep the point between the fingers anchored as their distance changes.
  function zoomTo(next, x = 0, y = 0, dx = 0, dy = 0) {
    next = Math.max(1, Math.min(10, next));
    const clamp = (v, overflow) => Math.sign(v) * Math.min(Math.abs(v), Math.max(0, overflow / 2));
    panX = clamp(x + dx + (panX - x) * next / scale, photo.offsetWidth * next - viewer.clientWidth);
    panY = clamp(y + dy + (panY - y) * next / scale, photo.offsetHeight * next - viewer.clientHeight);
    scale = next;
    photo.style.transform = `translate(${panX}px,${panY}px) scale(${scale})`;
    $('zoom-fit').textContent = Math.round(scale * 100) + '%';
    $('zoom-out').disabled = scale === 1;
    $('zoom-in').disabled = scale === 10;
  }

  function viewImage(url) {
    photo.src = url;
    viewer.showModal();
    zoomTo(1);
  }
  $('zoom-fit').onclick = () => zoomTo(1);
  $('zoom-in').onclick = () => zoomTo(scale * 1.5);
  $('zoom-out').onclick = () => zoomTo(scale / 1.5);
  $('image-close').onclick = () => viewer.close();
  viewer.onclose = () => {
    fingers.clear();
    tap = lastTap = null;
    photo.removeAttribute('src');
  };
  new ResizeObserver(() => { if (viewer.open) zoomTo(scale); }).observe(viewer);

  function point(e) {
    const rect = viewer.getBoundingClientRect();
    return { x: e.clientX - rect.left - rect.width / 2, y: e.clientY - rect.top - rect.height / 2 };
  }
  function gesture() {
    const [a, b = a] = fingers.values();
    return { x: (a.x + b.x) / 2, y: (a.y + b.y) / 2, span: Math.hypot(a.x - b.x, a.y - b.y) };
  }
  viewer.onpointerdown = (e) => {
    if (e.target.closest('button') || e.button !== 0 || fingers.size >= 2) return;
    viewer.setPointerCapture(e.pointerId);
    fingers.set(e.pointerId, point(e));
    tap = fingers.size === 1 ? point(e) : null;
    if (!tap) lastTap = null;
  };
  viewer.onpointermove = (e) => {
    if (!fingers.has(e.pointerId)) return;
    const prev = gesture();
    fingers.set(e.pointerId, point(e));
    const cur = gesture();
    if (tap && Math.hypot(cur.x - tap.x, cur.y - tap.y) > 8) tap = null;
    zoomTo(prev.span ? scale * cur.span / prev.span : scale, prev.x, prev.y, cur.x - prev.x, cur.y - prev.y);
  };
  viewer.onlostpointercapture = viewer.onpointercancel = (e) => {
    if (fingers.delete(e.pointerId)) tap = null;
  };
  viewer.onpointerup = (e) => {
    if (!fingers.delete(e.pointerId) || !tap) return;
    const { x, y } = tap;
    tap = null;
    if (lastTap && e.timeStamp - lastTap.time < 350 && Math.hypot(x - lastTap.x, y - lastTap.y) < 30) {
      zoomTo(scale > 1 ? 1 : 3, x, y);
      lastTap = null;
    } else {
      lastTap = { x, y, time: e.timeStamp };
    }
  };
  viewer.onwheel = (e) => {
    e.preventDefault();
    const { x, y } = point(e);
    zoomTo(scale * Math.exp(-e.deltaY * 0.005), x, y);
  };

  function renderImages() {
    const { activeRoot: root, activeSession: session } = state;
    const key = imageKey(root, session);
    const tray = $('image-tray');
    const busy = preparing.has(key) || uploading.has(key);
    $('btn-attach').disabled = busy;
    $('btn-attach').textContent = busy ? '…' : '+';
    $('btn-send').disabled = busy;
    const signature = JSON.stringify([key, draftImages(key)]);
    if (tray.dataset.images === signature) return;
    tray.dataset.images = signature;
    tray.replaceChildren();
    for (const id of draftImages(key)) {
      const item = document.createElement('div');
      item.innerHTML = '<button type="button" aria-label="View image"><img alt="Image"></button><button type="button" aria-label="Remove image">×</button>';
      tray.appendChild(item);
      const img = item.querySelector('img');
      readImage(id, root, session).then(url => {
        img.src = url;
        item.firstChild.onclick = () => viewImage(url);
      }).catch(() => { img.alt = 'Unavailable'; delete tray.dataset.images; });
      item.lastChild.onclick = () => {
        if (uploading.has(key)) return;
        setImages(key, draftImages(key).filter(x => x !== id));
        if (id.startsWith('local:')) imageStore('delete', id).catch(() => {});
      };
    }
  }

  async function encodeImage(file) {
    const image = new Image();
    image.src = await new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(reader.result);
      reader.onerror = () => reject(reader.error);
      reader.readAsDataURL(file);
    });
    await image.decode();
    const scale = Math.min(1, 2560 / Math.max(image.naturalWidth, image.naturalHeight));
    const canvas = document.createElement('canvas');
    canvas.width = Math.max(1, Math.round(image.naturalWidth * scale));
    canvas.height = Math.max(1, Math.round(image.naturalHeight * scale));
    const ctx = canvas.getContext('2d');
    ctx.fillStyle = '#fff';
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    ctx.drawImage(image, 0, 0, canvas.width, canvas.height);
    if (file.type === 'image/png') {
      const png = canvas.toDataURL();
      if (png.length < 4 * 1024 * 1024) return png;
    }
    for (const quality of [.91, .75, .55]) {
      const jpeg = canvas.toDataURL('image/jpeg', quality);
      if (jpeg.length < 4 * 1024 * 1024) return jpeg;
    }
    throw new Error('Image too large');
  }

  async function attachImages(files) {
    if (!state.activeRoot) return showToast('Pick a workspace first');
    const key = imageKey(state.activeRoot, state.activeSession);
    if (uploading.has(key) || preparing.has(key)) return showToast('Please wait for the other images');
    preparing.add(key);
    renderImages();
    try {
      for (const file of files) {
        if (draftImages(key).length >= 8) return showToast('Up to eight images per message');
        const id = 'local:' + crypto.getRandomValues(new Uint32Array(4)).join('-');
        await imageStore('put', await encodeImage(file), id);
        setImages(key, [...draftImages(key), id]);
      }
    } catch (_) {
      showToast('Could not attach the image. Try a PNG or JPEG with +.');
    } finally {
      preparing.delete(key);
      renderImages();
    }
  }

  $('btn-attach').onclick = () => $('image-picker').click();
  $('image-picker').onchange = e => {
    const files = Array.from(e.target.files);
    e.target.value = '';
    attachImages(files);
  };
  promptBox.addEventListener('paste', e => {
    const clipboard = e.clipboardData;
    if (!clipboard) return;
    const files = Array.from(clipboard.files || []).filter(file => file.type.startsWith('image/'));
    if (!files.length) {
      for (const item of clipboard.items || []) {
        const file = item.type.startsWith('image/') && item.getAsFile();
        if (file) files.push(file);
      }
    }
    if (!files.length) return;
    if (!clipboard.getData('text/plain')) e.preventDefault();
    attachImages(files);
  });

  async function sendImages(root, session, key, steer, agent) {
    const caption = promptBox.value;
    uploading.add(key);
    renderImages();
    try {
      const refs = [];
      for (const id of draftImages(key)) {
        if (!id.startsWith('local:')) { refs.push(id); continue; }
        const data = (await readImage(id)).split(',')[1];
        const saved = await rpc('dev/image/put', { root, session, data });
        setImages(key, draftImages(key).map(x => x === id ? saved.id : x));
        await imageStore('delete', id).catch(() => {});
        refs.push(saved.id);
      }
      if (root !== state.activeRoot || session !== state.activeSession) {
        return showToast('Session changed. Images saved in the original draft.');
      }
      if (caption !== promptBox.value || draftImages(key).length !== refs.length) {
        return showToast('Draft changed during upload. Check it and send again.');
      }
      const text = [...refs.map(id => '[dev-image:' + id + ']'), promptBox.value].join('\n');
      setImages(key, []);
      sendPrompt(root, session, text, steer, agent, true);
    } catch (e) {
      showToast('Image not sent. ' + e.message);
    } finally {
      uploading.delete(key);
      renderImages();
    }
  }

  const autoSize = CSS.supports('field-sizing', 'content');
  function fitPrompt() {
    if (!autoSize) {
      promptBox.style.height = 'auto';
      promptBox.style.height = promptBox.scrollHeight + 'px';
    }
    if (document.activeElement !== promptBox) promptBox.scrollTop = promptBox.scrollHeight;
  }
  promptBox.parentElement.addEventListener('click', e => {
    if (e.target === promptBox.parentElement) promptBox.focus();
  });
  promptBox.addEventListener('focus', () => {
    if (promptBox.scrollHeight <= promptBox.clientHeight) return;
    requestAnimationFrame(() => {
      if (document.activeElement !== promptBox || promptBox.selectionStart !== promptBox.selectionEnd) return;
      const end = promptBox.value.length;
      promptBox.setSelectionRange(end, end);
      promptBox.scrollTop = promptBox.scrollHeight;
    });
  });
  promptBox.addEventListener('blur', () => requestAnimationFrame(fitPrompt));
  let promptWidth;
  new ResizeObserver(([entry]) => {
    if (promptWidth !== entry.contentRect.width) {
      promptWidth = entry.contentRect.width;
      fitPrompt();
    }
    if (document.activeElement === promptBox && promptBox.selectionStart === promptBox.value.length) {
      promptBox.scrollTop = promptBox.scrollHeight;
    }
  }).observe(promptBox);
  // Reserve the floating controls' height only at the end of the scrollback.
  const chatResize = new ResizeObserver(() => {
    const height = $('chat-controls').offsetHeight;
    if (!height) return;
    $('transcript').style.setProperty('--controls-height', height + 'px');
    transcriptHeight = $('transcript').clientHeight;
    if (state.atBottom && !suggestion) scrollToBottom(true);
  });
  chatResize.observe($('transcript'), { box: 'border-box' });
  chatResize.observe($('chat-controls'));

  $('prompt-input').addEventListener('input', (e) => {
    saveDraft(e.target.value);
    if (!autoSize) fitPrompt();
  });

  $('prompt-input').addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) {
      e.preventDefault();
      submitPrompt(true);
    }
  });

  const sender = `web-${crypto.getRandomValues(new Uint32Array(2)).join('-')}-`;
  let sendId = 0;

  $('composer').onsubmit = (e) => {
    e.preventDefault();
    submitPrompt(false);
  };

  function offlineNotice(message) {
    const details = $('conn-details');
    details.textContent = message;
    if (!details.matches(':popover-open')) details.showPopover();
  }

  async function submitPrompt(steer) {
    const root = state.activeRoot;
    const session = state.activeSession;
    if (!root) return showToast('Pick a workspace first');
    const agent = $('sel-agent').value || undefined;
    if (state.ws?.readyState !== WebSocket.OPEN) return offlineNotice('Offline · your draft is still here. Send when connected.');
    const key = imageKey(root, session);
    if (preparing.has(key) || uploading.has(key)) return;
    if (draftImages(key).length) return sendImages(root, session, key, steer, agent);
    if (promptBox.value.trim()) return sendPrompt(root, session, promptBox.value, steer, agent, true);
    if (!steer) return;
    const group = queueGroups().find(g => g.merge);
    if (!group) return showToast('No messages queued');
    return takeQueued(group, true, root, session);
  }

  async function sendPrompt(root, session, text, steer, agent, fromDraft = false) {
    const current = () => root === state.activeRoot && session === state.activeSession;
    const client_id = sender + ++sendId;
    const sending = { kind: 'sending', root, session, client_id, text, steer, agent };
    sends.set(client_id, sending);
    try { localStorage.setItem(sendKey(client_id), JSON.stringify(sending)); } catch (_) {}
    if (fromDraft) {
      promptBox.value = '';
      promptBox.style.height = '';
      saveDraft('');
    }
    if (current()) {
      state.events.push(sending);
      flushTranscript();
      scrollToBottom(false);
    }

    try {
      await rpc('dev/send', { root, session, raw: true, note: text.trim(), agent, steer, client_id });
      settleSending(client_id);
    } catch (err) {
      if (sends.has(client_id)) {
        if (err.message === 'connection lost') {
          sending.checking = true;
        } else {
          sending.failed = true;
          sending.error = err.message;
          try { localStorage.setItem(sendKey(client_id), JSON.stringify(sending)); } catch (_) {}
        }
        state.dirtyFull = true;
      }
      if (!sends.has(client_id) && !/cancelled|removed from the queue/.test(err.message)) showToast(err.message);
    }
    if (current() && state.dirtyFull) flushTranscript();
  }

  $('btn-cancel').onclick = () => {
    if (!state.activeRoot) return;
    rpc('dev/cancel', { root: state.activeRoot, session: state.activeSession }).catch((e) => showToast(e.message));
  };

  $('sel-agent').onchange = async () => {
    if (!state.activeRoot) return;
    const next = $('sel-agent').value;
    try {
      await rpc('dev/switch', { root: state.activeRoot, session: state.activeSession, agent: next });
      await subscribeCurrent();
    } catch (e) {
      showToast(e.message);
      $('sel-agent').value = sessionAgent(state.activeRoot, state.sessionInfo);
    }
  };

  async function createNewSession(mode, isolated) {
    if (!state.activeRoot) return;
    try {
      const entry = await rpc('dev/session/create', {
        root: state.activeRoot,
        mode,
        source: state.activeSession,
        isolated: !!isolated,
      });
      state.activeSession = entry.name;
      closeMobileSidebar();
      await subscribeCurrent();
    } catch (e) {
      showToast(e.message);
    }
  }

  $('btn-fork').onclick = () => createNewSession('fork', false);
  $('btn-fork-wt').onclick = () => createNewSession('fork', true);
  $('btn-blank').onclick = () => createNewSession('blank', false);

  $('btn-isolate').onclick = async () => {
    if (!state.activeRoot) return;
    try {
      await rpc('dev/session/isolate', { root: state.activeRoot, session: state.activeSession });
      closeMobileSidebar();
      await subscribeCurrent();
    } catch (e) {
      showToast(e.message);
    }
  };

  $('btn-tell').onclick = async () => {
    if (!state.activeRoot) return;
    const others = state.sessions.map((s) => s.name).filter((n) => n !== state.activeSession);
    const target = prompt(`Send message to session (${others.join(', ') || 'main'}):`, others[0] || 'main');
    if (!target) return;
    const text = prompt(`Message from ${state.activeSession} to ${target}:`);
    if (!text) return;
    try {
      await rpc('dev/session/tell', {
        root: state.activeRoot,
        session: target,
        from: state.activeSession,
        message: text,
      });
      showToast(`Sent to ${target}`);
    } catch (e) {
      showToast(e.message);
    }
  };

  $('btn-approve-file').onclick = async () => {
    if (!state.selectedReviewFile) return;
    try {
      await rpc('dev/approve', {
        root: state.selectedReviewTree || state.activeRoot,
        files: [{ path: state.selectedReviewFile, content: state.selectedReviewContent }],
      });
      state.selectedReviewFile = null;
      await updateReviewBadge();
      renderReviewList();
    } catch (e) {
      showToast(e.message);
    }
  };

  $('btn-quote-file').onclick = () => {
    if (state.selectedReviewFile) {
      quoteIntoPrompt(`@${state.selectedReviewFile}`);
    }
  };

  $('refresh-ws').onclick = async () => {
    const [watchRes, wsRes] = await Promise.all([
      rpc('dev/roots'),
      rpc('dev/workspaces').catch(() => ({ workspaces: [] })),
    ]);
    localRoots = watchRes.roots || [];
    localWorkspaces = wsRes.workspaces || [];
    mergeLists();
    await loadPeers();
    renderWorkspaces();
  };

  // A workspace of its own, with nothing of what the hosts hold: a made home, no tree. Named
  // after the moment unless the user names it.
  $('new-ws').onclick = async () => {
    const form = $('new-ws-form');
    if (!form.classList.toggle('hidden')) {
      await loadPeers();
      const sel = $('new-ws-host');
      sel.innerHTML = '';
      sel.add(new Option('this host', ''));
      for (const host of peer.hosts) sel.add(new Option(host, host));
      sel.classList.toggle('hidden', peer.hosts.length === 0);
      const now = new Date();
      const two = (n) => String(n).padStart(2, '0');
      $('new-ws-name').value =
        `scratch-${two(now.getMonth() + 1)}${two(now.getDate())}-${two(now.getHours())}${two(now.getMinutes())}`;
      $('new-ws-name').select();
    }
  };
  $('new-ws-cancel').onclick = () => $('new-ws-form').classList.add('hidden');
  $('new-ws-form').onsubmit = async (e) => {
    e.preventDefault();
    const name = $('new-ws-name').value.trim();
    if (!name) return;
    const host = $('new-ws-host').value;
    try {
      const made = await rpc('dev/workspace/create', host ? { name, host } : { name });
      $('new-ws-form').classList.add('hidden');
      switchTab('chat');
      state.activeRoot = qualify(host, made.home);
      state.activeSession = 'main';
      await reloadWorkspaces();
      closeMobileSidebar();
      renderWorkspaces();
      await subscribeCurrent();
    } catch (err) {
      showToast(err.message);
    }
  };

  // A workspace made for a conversation and nothing else: dev made its home and it holds no
  // tree, so deleting it loses a conversation and what the agent left in that home.
  function scratch(ws) {
    return !!ws && ws.kind === 'made' && !(ws.trees || []).length;
  }

  $('btn-delete-ws').onclick = async () => {
    const root = state.activeRoot;
    const ws = state.workspaces.find((w) => w.home === root);
    if (!scratch(ws)) return;
    const host = hostOf(root);
    const label = labelOf(root, ws.name);
    if (!confirm(`Delete the workspace ${label}? Its conversation and the files in its folder go, and an agent at work there is stopped.`)) return;
    const params = { workspace: host ? root.slice(`dev://${host}`.length) : root, confirm: true, force: true };
    if (host) params.host = host;
    try {
      await rpc('dev/workspace/delete', params);
    } catch (err) {
      return showToast(err.message);
    }
    saveRecent(recent.filter(s => s.root !== root));
    subscription = null;
    switchTab('chat');
    state.activeRoot = null;
    renderImages();
    refreshHippo();
    ingestReplay([]);
    state.activeSession = 'main';
    state.sessions = [];
    state.sessionInfo = null;
    const [rootsRes, wsRes] = await Promise.all([
      rpc('dev/roots').catch(() => ({ roots: localRoots })),
      rpc('dev/workspaces').catch(() => ({ workspaces: localWorkspaces })),
    ]);
    localRoots = rootsRes.roots || [];
    localWorkspaces = wsRes.workspaces || [];
    mergeLists();
    await loadPeers();
    renderWorkspaces();
    renderSessions();
    renderHeader();
    showToast(`deleted ${label}`);
  };

  $('btn-refresh-top').onclick = refreshTop;
  $('btn-refresh-prs').onclick = refreshPrs;

  $('btn-logout').onclick = async () => {
    saveRecent([]);
    await postJson('/api/logout', {}).catch(() => {});
    if (state.ws) state.ws.close();
    showAuthScreen();
  };

  boot();
})();
