/* amber web — phone client. No framework, no bundler, no CDN.
 *
 * Contract (server):
 *   POST /api/auth      body = token (from the URL fragment) -> HttpOnly cookie
 *   GET  /api/sessions  -> {sessions:[{name, kind, cwd, run_state, alive, title?}], layout}
 *   GET  /ws            JSON TEXT control frames + raw BINARY pty bytes
 *     up:   {t:'open',name} | {t:'close',name} | {t:'set-title',name,title} | BINARY = input bytes
 *           | {t:'tasks',id,open,history} | {t:'task-action',id,name,pid,startTime,wholeTree,action}
 *     down: BINARY = pty output | {t:'sessions',sessions} | {t:'exit',name,code}
 *           | {t:'error',msg} | correlated {t:'created',name} then
 *             {t:'titleSet',name,title}
 *           | {t:'tasks',id,report} or {t:'tasks',id,unavailable:true}
 *           | {t:'task-action-done',id,reached,error}
 *
 * HARD RULE (spec §4): the phone NEVER sends a resize — a pty's winsize is
 * shared with the desktop app, so a resize would reflow the user's live panes
 * and corrupt a running claude TUI. Nothing here is wired to `term.onResize`,
 * the fit addon is not loaded, and there is no resize message in the protocol.
 * Readability is handled entirely client-side (CSS transform zoom).
 */
'use strict';

var ENC = typeof TextEncoder !== 'undefined' ? new TextEncoder() : null;

/* ---------------- pure helpers (unit-checkable, no DOM) ---------------- */

// `amber-<ws>-<tab>-<ord>-<id>` (shared/names.ts grammar).
function parseName(name) {
  var m = /^amber-(\d+)-(\d+)-(\d+)-([A-Za-z0-9]+)$/.exec(name);
  return m ? { ws: +m[1], tab: +m[2], ord: +m[3], id: m[4] } : null;
}

var idCounter = 0;
function makeId() {
  idCounter = (idCounter + 1) % 0xffff;
  // Time + counter: unique within a page load, no crypto needed.
  return (Date.now().toString(36) + idCounter.toString(36)).replace(/[^a-z0-9]/g, '');
}

// Last two path segments, `~` for $HOME-ish prefixes we can't know — keep it dumb.
function shortCwd(cwd) {
  if (!cwd) return '';
  var parts = cwd.split('/').filter(Boolean);
  return (parts.length > 2 ? '…/' : '/') + parts.slice(-2).join('/');
}

// Ctrl+<char> -> control byte. Returns null when the char has no control form
// (caller then sends the char unmodified).
function ctrlByte(ch) {
  if (ch.length !== 1) return null;
  if (ch === '?') return 0x7f; // Ctrl-? = DEL
  var c = ch.toUpperCase().charCodeAt(0);
  if (c === 32) return 0x00; // Ctrl-Space = NUL
  if (c >= 64 && c <= 95) return c & 0x1f; // @A-Z[\]^_
  return null;
}

// Arrows must follow the terminal's cursor-key mode: SS3 (\x1bO_) in
// application mode (claude, vim, readline in some modes), CSI (\x1b[_) in
// normal mode. Sending the wrong one breaks arrows in exactly those apps.
function arrowSeq(dir, appMode, ctrl, shift) {
  var f = { up: 'A', down: 'B', right: 'C', left: 'D' }[dir];
  if (!f) return '';
  // Modified arrows are always the CSI modifier form (Shift=2, Ctrl=5, both=6).
  if (ctrl || shift) return '\x1b[1;' + ((shift ? 1 : 0) + (ctrl ? 4 : 0) + 1) + f;
  return (appMode ? '\x1bO' : '\x1b[') + f;
}

// Bracketed-paste frame, normalizing newlines to CR. Used when a supervised Pi
// pane lost its negotiated mode (same cold-attach case terminalClipboard.ts
// handles for the React client): xterm's own paste would send bare text the Pi
// editor does not treat as one paste.
function bracketWrap(text) {
  return '\x1b[200~' + text.replace(/\r?\n/g, '\r') + '\x1b[201~';
}

// Key-bar key -> string to send (arrows need the mode, hence the flags).
function keyBytes(key, appMode, ctrl, shift) {
  switch (key) {
    case 'esc': return '\x1b';
    case 'tab': return shift ? '\x1b[Z' : '\t';
    case 'shift-tab': return '\x1b[Z';
    case 'enter': return shift && !ctrl ? '\x1b\r' : '\r';
    case 'ctrl-c': return '\x03';
    case 'page-up': return (ctrl || shift) ? '\x1b[5;' + ((shift ? 1 : 0) + (ctrl ? 4 : 0) + 1) + '~' : '\x1b[5~';
    case 'page-down': return (ctrl || shift) ? '\x1b[6;' + ((shift ? 1 : 0) + (ctrl ? 4 : 0) + 1) + '~' : '\x1b[6~';
    case 'up': case 'down': case 'left': case 'right': return arrowSeq(key, appMode, ctrl, shift);
    default: return '';
  }
}

function backoffMs(attempt) {
  return Math.min(10000, 500 * Math.pow(2, Math.min(attempt, 5)));
}

/* ---- tasks: the same words and figures as app/src/renderer/taskManager.ts ---- */

var TASK_ACTIONS = [
  ['interrupt', 'Interrupt'],
  ['pause', 'Pause'],
  ['continue', 'Continue'],
  ['end', 'End'],
  ['force-end', 'Force end']
];

// The program with its script.
function taskLabel(process) {
  return process.script === undefined ? process.name : process.name + ' ' + process.script;
}

// 1000 is one core fully busy.
function taskCpu(cpu) {
  return cpu === undefined ? '—' : Math.round(cpu / 10) + '%';
}

function taskSize(kb) {
  var mb = Math.round(kb / 1024);
  return mb < 1024 ? mb + ' MB' : Number((mb / 1024).toFixed(1)) + ' GB';
}

function taskMemory(usedKb, limitKb) {
  if (usedKb === undefined || usedKb === null) return '—';
  var used = taskSize(usedKb);
  if (!limitKb) return used;
  var limit = taskSize(limitKb);
  return (used.slice(-2) === limit.slice(-2) ? used.slice(0, -3) : used) + ' of ' + limit;
}

// The busiest first; what wasn't measured comes last.
function taskPanes(panes) {
  function busy(pane) { return pane.cpu === undefined ? -1 : pane.cpu; }
  return panes.slice().sort(function (a, b) { return busy(b) - busy(a) || a.slot - b.slot; });
}

// Each process below the one that started it, with the number of processes from
// there on down.
function taskTree(processes) {
  var listed = {}, placed = {}, rows = [];
  processes.forEach(function (p) { listed[p.pid] = true; });
  function place(process, depth) {
    placed[process.pid] = true;
    var row = { process: process, depth: depth, size: 1 };
    rows.push(row);
    processes.forEach(function (child) {
      if (child.parent === process.pid && !placed[child.pid]) row.size += place(child, depth + 1);
    });
    return row.size;
  }
  processes.forEach(function (p) { if (p.parent === p.pid || !listed[p.parent]) place(p, 0); });
  // Only processes that name each other as parent are left.
  processes.forEach(function (p) { if (!placed[p.pid]) place(p, 0); });
  return rows;
}

function taskQuestion(action, process, pane, count) {
  var it = taskLabel(process);
  var verb = TASK_ACTIONS.filter(function (entry) { return entry[0] === action; })[0][1];
  var main = pane.main && pane.main.pid === process.pid ? pane.main : null;
  var ends = action !== 'interrupt';
  var agent = !!main && main.is_agent;
  var text = action === 'end' ? it + ' in ' + pane.title + ' is asked to finish.'
    : action === 'force-end' ? it + ' in ' + pane.title + ' stops at once. Unsaved work is lost.'
      : agent ? 'The agent quits and leaves a shell in ' + pane.title + '. Its conversation stays saved.'
        : 'This is like pressing Ctrl-C in ' + pane.title + '.';
  if (ends && agent) text += ' Amber then starts it again with the same conversation. To stop it and free its memory, freeze the pane instead.';
  if (ends && main && !agent) text += " This is the pane's shell. Ending it closes the pane.";
  if (count > 1) text += ' This affects ' + count + ' processes.';
  return { title: verb + ' ' + it + '?', text: text, confirm: verb, offerFreeze: ends && agent };
}

/* ---------------- app ---------------- */

function main() {
  var $ = function (id) { return document.getElementById(id); };
  var viewList = $('view-list'), viewTerm = $('view-term');
  var listEl = $('list'), countEl = $('list-count'), bannerEl = $('banner');
  var filterEl = $('session-filter');
  var wsBarEl = $('ws-bar'), tabBarEl = $('tab-bar'), mosaicEl = $('mosaic');
  var screenEl = $('screen'), sizerEl = $('sizer'), stageEl = $('stage'), hostEl = $('host');
  var titleEl = $('term-title'), ctrlBtn = $('k-ctrl'), shiftBtn = $('k-shift');

  var ws = null;
  var attempt = 0;
  var reconnectTimer = 0;
  var sessions = [];
  var layout = null;      // server-rendered mosaic, or null (fall back to the flat list)
  var frozen = {};        // paneId -> true, rebuilt from layout.frozen on every push
  var curWs = null;       // selected workspace id, null = follow the server's activeWorkspace
  var curTab = null;      // selected tab id within curWs
  var filterQuery = '';
  // Browser title requests are correlated by the daemon name + normalized title.
  // The server routes acknowledgements only to the requesting socket; this
  // client timeout covers an older daemon that silently skips SetTitle.
  var pendingTitle = {};
  var TITLE_ACK_TIMEOUT_MS = 5000;
  var FRIENDLY_TITLE_EDGE_SPACE = /^\p{White_Space}+|\p{White_Space}+$/gu;
  var open = null;        // session name currently open (survives reconnects)
  var freshBacklog = false; // next binary frame is the replayed scrollback
  var term = null;
  var ctrlSticky = false;
  var shiftSticky = false;
  var ready = false;
  var generation = 0;
  var needsOpen = false;
  var lastTrigger = null;
  function setReady(next) {
    if (!next) {
      generation++;
      setCtrl(false); setShift(false);
    }
    ready = next;
    var row = open && sessionByName(open);
    var paused = !ready || !row || row.alive === false || row.run_state === 'suspended' || !!row.paused;
    $('pause').hidden = !ready || !row || row.alive === false || !row.paused;
    $('keybar').querySelectorAll('button').forEach(function (button) { button.disabled = paused; });
    if (term) term.options.disableStdin = !!paused;
  }
  var zoom = +(localStorage.getItem('amber.zoom') || 1) || 1;
  // Geometry: the server reports each session's live pty cols/rows, and xterm is
  // sized to MATCH them (a full-screen TUI only renders correctly then). This
  // follows the pty; it never drives it. GEOMS is the fallback cycler used only
  // when a session arrives without those fields (older daemon).
  var GEOMS = [[80, 24], [100, 30], [120, 30], [132, 43], [160, 48]];
  var geomIdx = +(localStorage.getItem('amber.geom') || 0) || 0;

  var XTERM_PAD = 4; // must match `.xterm { padding }` in style.css
  var MOUSE_RESET = '\x1b[?1000l\x1b[?1001l\x1b[?1002l\x1b[?1003l\x1b[?1004l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l';
  var ALT_SCREEN_EXIT = '\x1b[?1049l';
  var THEME = {
    background: '#0c0c0f', foreground: '#e6e6ec', cursor: '#7c6cff',
    cursorAccent: '#0c0c0f', selectionBackground: 'rgba(124,108,255,0.30)',
    black: '#1b1b22', red: '#ff5c5c', green: '#52d273', yellow: '#ffb454',
    blue: '#4d9fff', magenta: '#7c6cff', cyan: '#4dd6c8', white: '#c8c8d2',
    brightBlack: '#64646f', brightRed: '#ff7b7b', brightGreen: '#78e094',
    brightYellow: '#ffc879', brightBlue: '#78b6ff', brightMagenta: '#9d90ff',
    brightCyan: '#79e2d6', brightWhite: '#f4f4f8'
  };

  function banner(msg, kind) {
    if (!msg) { bannerEl.hidden = true; return; }
    bannerEl.textContent = msg;
    bannerEl.className = 'banner' + (kind ? ' ' + kind : '');
    bannerEl.hidden = false;
  }

  /* ---------- session list / mosaic ---------- */

  // Dispatcher: the flat list when the server has no sidecar (or it renders
  // to no workspaces at all), the workspace/tab/tile mosaic otherwise.
  function renderList() {
    countEl.textContent = sessions.length ? sessions.length + ' session' + (sessions.length === 1 ? '' : 's') : '';
    if (filterQuery.trim()) {
      wsBarEl.hidden = tabBarEl.hidden = mosaicEl.hidden = true;
      listEl.hidden = false;
      return renderFlatList();
    }
    frozen = {};
    (layout && layout.frozen || []).forEach(function (name) { frozen[name] = true; });
    if (!layout || !layout.workspaces || !layout.workspaces.length) {
      wsBarEl.hidden = tabBarEl.hidden = mosaicEl.hidden = true;
      listEl.hidden = false;
      return renderFlatList();
    }
    listEl.hidden = true;
    wsBarEl.hidden = tabBarEl.hidden = mosaicEl.hidden = false;

    // Resolve the selection against what the server actually sent — the desktop
    // can close the ws/tab we were looking at at any moment.
    var wss = layout.workspaces;
    var ws = wss.filter(function (w) { return w.ws === curWs; })[0];
    if (!ws) ws = wss.filter(function (w) { return w.ws === layout.activeWorkspace; })[0] || wss[0];
    curWs = ws.ws;
    var tab = ws.tabs.filter(function (t) { return t.tab === curTab; })[0];
    if (!tab) tab = ws.tabs.filter(function (t) { return t.tab === ws.activeTab; })[0] || ws.tabs[0];
    curTab = tab.tab;

    renderWsBar(wss, ws);
    renderTabBar(ws, tab);
    mosaicEl.textContent = '';
    mosaicEl.appendChild(renderNode(tab.tree));

    // Panes this client asked for that the server has not confirmed yet.
    Object.keys(pending).forEach(function (name) {
      var p = parseName(name);
      if (!p || p.ws !== curWs || p.tab !== curTab) return;
      if (sessionByName(name)) { delete pending[name]; return; }
      var ph = document.createElement('div');
      ph.className = 'tile pending';
      ph.textContent = 'starting…';
      mosaicEl.appendChild(ph);
    });
  }

  function pill(text, on, click) {
    var b = document.createElement('button');
    b.type = 'button';
    b.className = 'pill' + (on ? ' on' : '');
    b.textContent = text;
    b.setAttribute('aria-pressed', String(on));
    b.addEventListener('click', click);
    return b;
  }

  function renderWsBar(wss, cur) {
    wsBarEl.textContent = '';
    wss.forEach(function (w) {
      wsBarEl.appendChild(pill(w.label || ('ws ' + w.ws), w.ws === cur.ws, function () {
        curWs = w.ws; curTab = null; renderList();
      }));
    });
  }

  function renderTabBar(ws, cur) {
    tabBarEl.textContent = '';
    ws.tabs.forEach(function (t) {
      tabBarEl.appendChild(pill(t.label || ('tab ' + t.tab), t.tab === cur.tab, function () {
        curTab = t.tab; renderList();
      }));
    });

    var add = pill('+ pane', false, function () {
      var kind = window.prompt('kind: shell, claude, grok, codex, opencode, hermes or pi', 'shell');
      if (!kind) return;
      var s = sessionByName(firstPaneOf(ws, cur)) || sessions[0];
      var folder = window.prompt('Working directory on the host', (s && s.cwd) || '');
      if (folder === null) return;
      if (!folder.startsWith('/') || /[\r\n\0]/.test(folder)) { banner('Enter a host folder starting with /.', 'warn'); return; }
      newPane(kind.trim(), folder);
    });
    add.classList.add('pill-add');
    tabBarEl.appendChild(add);
  }

  // cwd for a new pane: the tab's first pane, falling back to any session.
  function firstPaneOf(ws, tab) {
    var found = null;
    (function walk(n) {
      if (!n || found) return;
      if (n.kind === 'leaf') { found = n.paneId; return; }
      walk(n.a); walk(n.b);
    })(tab.tree);
    return found;
  }

  // The tree the server sent, drawn as nested flexbox at its real ratios.
  function renderNode(n) {
    if (!n) return document.createElement('div');
    if (n.kind === 'leaf') return tile(n.paneId);
    var box = document.createElement('div');
    box.className = 'split ' + (n.dir === 'v' ? 'v' : 'h');
    var a = renderNode(n.a), b = renderNode(n.b);
    var r = Math.min(0.95, Math.max(0.05, n.ratio || 0.5));
    a.style.flex = r; b.style.flex = 1 - r;
    box.appendChild(a); box.appendChild(b);
    return box;
  }

  function sessionByName(name) {
    return sessions.filter(function (x) { return x.name === name; })[0] || null;
  }

  function sessionKindLabel(kind) {
    return kind || 'shell';
  }

  function sessionTitle(s) {
    return normalizeTitle(s && s.title) || shortCwd(s ? s.cwd : '');
  }

  function matchesFilter(s) {
    var q = filterQuery.trim().toLowerCase();
    if (!q) return true;
    var text = [s.title, s.cwd, s.name, s.kind, s.branch, stateLabel(s)].filter(Boolean).join(' ').toLowerCase();
    return q.split(/\s+/).every(function (token) {
      return /^#?\d+$/.test(token) ? String(s.slot) === token.replace(/^#/, '') : text.indexOf(token) >= 0;
    });
  }

  function stateLabel(s) {
    if (!s.alive) return 'Exited';
    if (s.paused) return 'Paused: low memory';
    return ({ 'suspended': 'Frozen', 'memory-suspended': 'Parked', 'resource-suspended': 'Parked',
      'claude-retrying': 'Retrying', 'shell-fallback': 'In shell', 'suspend-failed': 'Freeze failed'
    })[s.run_state] || sessionKindLabel(s.kind);
  }

  // Lowest ord not taken by a live session in this ws/tab. Needs the live
  // `sessions` closure, so unlike `parseName`/`makeId` this can't be a
  // top-level pure helper.
  function freeOrd(ws, tab) {
    var used = {};
    sessions.forEach(function (s) {
      var p = parseName(s.name);
      if (p && p.ws === ws && p.tab === tab) used[p.ord] = true;
    });
    var n = 0;
    while (used[n]) n++;
    return n;
  }

  function paneName(ws, tab, ord, id) {
    return 'amber-' + ws + '-' + tab + '-' + ord + '-' + (id || makeId());
  }

  function tile(paneId) {
    var s = sessionByName(paneId);
    var isFrozen = !!frozen[paneId];
    var el = document.createElement('button');
    el.type = 'button';
    el.className = 'tile' + (s && !s.alive ? ' dead' : '') + (isFrozen ? ' frozen' : '');
    el.dataset.pane = paneId;
    if (!s) { el.textContent = paneId; return el; }   // server/session race — next push fixes it

    var head = document.createElement('span');
    head.className = 'tile-head';
    var slot = document.createElement('span');
    slot.className = 'tile-slot';
    slot.textContent = s.slot ? '#' + s.slot : '';
    var dot = document.createElement('span');
    dot.className = 'dot k-' + (s.kind || 'shell');
    dot.title = s.kind || 'shell';
    head.appendChild(slot);
    head.appendChild(dot);
    if (isFrozen) {
      // Display-only (spec §6.1: the mosaic shows it, cannot change it); the
      // tile stays tappable — a shell freeze is display-only on the daemon too.
      var fz = document.createElement('span');
      fz.className = 'tile-frozen';
      fz.textContent = '❄';
      fz.title = 'frozen';
      head.appendChild(fz);
    }

    var title = document.createElement('span');
    title.className = 'tile-title';
    title.textContent = sessionTitle(s);

    var tag = document.createElement('span');
    tag.className = 'tile-tag';
    tag.textContent = stateLabel(s);
    var menu = document.createElement('button');
    menu.type = 'button';
    menu.className = 'tile-menu';
    menu.setAttribute('aria-label', 'Actions for ' + sessionTitle(s) + (s.slot ? ' #' + s.slot : ''));
    menu.textContent = '⋯';
    menu.addEventListener('click', function (e) {
      e.stopPropagation();          // don't open the terminal
      var agent = s.kind === 'claude' || s.kind === 'grok' || s.kind === 'codex' || s.kind === 'opencode' || s.kind === 'hermes' || s.kind === 'pi';
      var choices = ['title', 'close'];
      if (agent) choices.push(s.run_state === 'suspended' ? 'unfreeze' : 'freeze');
      choices.push('move to tab…');
      var pick = window.prompt(paneId + '\n' + choices.join(' / '), choices[0]);
      if (pick === 'title') {
        var nextTitle = window.prompt('friendly title (blank clears)', s.title || '');
        if (nextTitle !== null) requestTitle(paneId, nextTitle);
      } else if (pick === 'close') {
        if (window.confirm('Kill ' + sessionTitle(s) + ' in ' + s.cwd + '? This stops the process.')) killPane(paneId);
      }
      else if (pick === 'freeze') setFrozen(paneId, true);
      else if (pick === 'unfreeze') setFrozen(paneId, false);
      else if (pick && pick.indexOf('move') === 0) {
        var t = window.prompt('move to tab number', String(curTab));
        if (t === null) return;
        var tabNum = parseInt(t, 10);
        if (isNaN(tabNum)) { banner('invalid tab number', 'warn'); return; }
        movePane(paneId, curWs, tabNum);
      }
    });
    var wrap = document.createElement('div');
    wrap.className = 'tile-wrap';
    wrap.appendChild(el);
    wrap.appendChild(menu);

    el.appendChild(head);
    el.appendChild(title);
    el.appendChild(tag);
    if (s.branch) {
      var branch = document.createElement('bdi');
      branch.className = 'branch';
      branch.textContent = s.branch;
      el.appendChild(branch);
    }
    el.addEventListener('click', function () { openSession(paneId, el); });
    return wrap;
  }

  function renderFlatList() {
    listEl.textContent = '';
    var visible = sessions.filter(matchesFilter);
    if (!visible.length) {
      var empty = document.createElement('p');
      empty.className = 'empty';
      empty.textContent = sessions.length ? 'No matching panes.' : 'No sessions. Start one from the desktop app.';
      listEl.appendChild(empty);
      return;
    }
    if (!sessions.length) {
      var empty = document.createElement('p');
      empty.className = 'empty';
      empty.textContent = 'No sessions. Start one from the desktop app.';
      listEl.appendChild(empty);
      return;
    }
    var groups = new Map();
    visible.forEach(function (s) {
      var p = parseName(s.name);
      var key = p ? 'Workspace ' + p.ws + ' · Tab ' + p.tab : 'Other';
      if (!groups.has(key)) groups.set(key, []);
      groups.get(key).push(s);
    });
    Array.from(groups.keys()).sort().forEach(function (key) {
      var h = document.createElement('h2');
      h.className = 'group';
      h.textContent = key;
      listEl.appendChild(h);
      groups.get(key).forEach(function (s) { listEl.appendChild(row(s)); });
    });
  }

  function row(s) {
    var b = document.createElement('button');
    b.className = 'row' + (s.alive ? '' : ' dead');
    b.type = 'button';

    var dot = document.createElement('span');
    dot.className = 'dot k-' + (s.kind || 'shell');
    dot.title = s.kind || 'shell';
    b.appendChild(dot);

    var mid = document.createElement('span');
    mid.className = 'row-mid';
    var t = document.createElement('span');
    t.className = 'row-title';
    var p = parseName(s.name);
    t.textContent = normalizeTitle(s.title) || sessionKindLabel(s.kind) + (p ? ' · pane ' + p.ord : ' · ' + s.name);
    var sub = document.createElement('span');
    sub.className = 'row-sub';
    if (s.slot) t.textContent = '#' + s.slot + ' · ' + t.textContent;
    sub.textContent = shortCwd(s.cwd) + (s.branch ? ' · ' + s.branch : '');
    mid.appendChild(t);
    mid.appendChild(sub);
    b.appendChild(mid);

    var tag = document.createElement('span');
    tag.className = 'tag';
    tag.textContent = stateLabel(s);
    b.appendChild(tag);

    b.addEventListener('click', function () { openSession(s.name, b); });
    return b;
  }

  /* ---------- tasks ---------- */

  var TASKS_EVERY_MS = 3000;
  var TASK_ANSWER_MS = 10000;
  var tasksEl = $('view-tasks'), taskListEl = $('task-list'), sheetEl = $('task-sheet');
  var treeEl = $('task-tree'), treeOnEl = $('task-tree-on');
  var tasks = null;         // the last report
  var tasksMissing = false; // the daemon is too old for it
  var taskOpen = {};        // pane name -> true: its processes are shown
  var taskTimer = 0;
  var taskNoticeTimer = 0;
  var taskId = 0;
  var taskWaiting = {};     // request id -> {label, timer}
  var taskHeld = false;     // a finger is down: a rebuilt row would lose the tap

  function make(tag, className, text) {
    var el = document.createElement(tag);
    if (className) el.className = className;
    if (text !== undefined) el.textContent = text;
    return el;
  }

  function taskNotice(text) {
    clearTimeout(taskNoticeTimer);
    banner(text, 'warn');
    taskNoticeTimer = setTimeout(function () { if (ready && bannerEl.textContent === text) banner(''); }, 6000);
  }

  function askTasks() {
    clearTimeout(taskTimer);
    if (tasksEl.hidden) return;
    taskTimer = setTimeout(askTasks, TASKS_EVERY_MS);
    if (!document.hidden && ready) send({ t: 'tasks', id: ++taskId, open: Object.keys(taskOpen), history: false });
  }

  function showTasks() {
    history.pushState({ amberTasks: true }, '');
    viewList.hidden = true;
    tasksEl.hidden = false;
    renderTasks();
    askTasks();
    $('tasks-back').focus({ preventScroll: true });
  }

  function leaveTasks() {
    clearTimeout(taskTimer);
    if (sheetEl.open) sheetEl.close();
    tasksEl.hidden = true;
    viewList.hidden = false;
    tasks = null;
    $('tasks-open').focus({ preventScroll: true });
  }

  function taskPaneTitle(pane) {
    var s = sessionByName(pane.name);
    return '#' + pane.slot + ' ' + (s ? sessionTitle(s) : pane.name);
  }

  function taskFigures(cpu, memory) {
    var figures = make('span', 'task-figures');
    figures.appendChild(make('strong', '', taskCpu(cpu)));
    figures.appendChild(make('span', '', memory));
    return figures;
  }

  function taskPaneEl(pane) {
    var s = sessionByName(pane.name);
    var box = make('div', 'task-pane');
    var head = make('button', 'row');
    head.type = 'button';
    head.dataset.key = pane.name;
    head.setAttribute('aria-expanded', String(!!taskOpen[pane.name]));
    var mid = make('span', 'row-mid');
    mid.appendChild(make('span', 'row-title', taskPaneTitle(pane)));
    mid.appendChild(make('span', 'row-sub', (s ? stateLabel(s) + ' · ' : '') + pane.process_count + (pane.process_count === 1 ? ' process' : ' processes')));
    head.appendChild(mid);
    head.appendChild(taskFigures(pane.cpu, taskMemory(pane.memory_kb, s && s.memory_limit_kb)));
    head.addEventListener('click', function () {
      if (taskOpen[pane.name]) delete taskOpen[pane.name];
      else { taskOpen[pane.name] = true; askTasks(); }
      renderTasks();
    });
    box.appendChild(head);
    if (!taskOpen[pane.name]) return box;
    if (!pane.processes) { box.appendChild(make('p', 'task-note', 'Loading processes…')); return box; }
    if (!pane.processes.length) box.appendChild(make('p', 'task-note', 'No processes.'));
    taskTree(pane.processes).forEach(function (row) { box.appendChild(taskProcessEl(pane, row)); });
    if (pane.not_listed) box.appendChild(make('p', 'task-note', pane.not_listed + ' more ' + (pane.not_listed === 1 ? 'process isn’t' : 'processes aren’t') + ' listed.'));
    return box;
  }

  function taskProcessEl(pane, row) {
    var process = row.process;
    var el = make('button', 'task-process');
    el.type = 'button';
    el.dataset.key = pane.name + ' ' + process.pid + ' ' + process.start_time;
    el.setAttribute('aria-haspopup', 'dialog');
    el.style.paddingLeft = 12 + Math.min(row.depth, 8) * 14 + 'px';
    var mid = make('span', 'row-mid');
    mid.appendChild(make('span', '', taskLabel(process)));
    var facts = [process.pid].concat((process.ports || []).map(function (port) { return ':' + port; }));
    if (process.paused) facts.push('Paused');
    if (process.left_behind) facts.push('left behind');
    mid.appendChild(make('span', 'row-sub', facts.join(' · ')));
    el.appendChild(mid);
    el.appendChild(taskFigures(process.cpu, taskSize(process.memory_kb)));
    el.addEventListener('click', function () { taskSheet(pane, row); });
    return el;
  }

  function renderTasks() {
    if (tasksEl.hidden || taskHeld) return;
    var machine = tasks && tasks.machine;
    $('task-machine').textContent = !machine ? '' : 'CPU ' + taskCpu(machine.cpu) +
      (machine.total_kb && machine.available_kb !== undefined ? ' · Memory ' + taskMemory(machine.total_kb - machine.available_kb, machine.total_kb) : '');
    var parts = tasksMissing ? [make('p', 'empty', 'Restart Amber to see CPU and processes here.')]
      : !tasks ? [make('p', 'empty', ready ? 'Loading…' : 'Not connected.')]
        : !tasks.panes.length ? [make('p', 'empty', 'No sessions. Start one from the desktop app.')]
          : taskPanes(tasks.panes).map(taskPaneEl);
    var focused = taskListEl.contains(document.activeElement) ? document.activeElement.dataset.key : undefined;
    taskListEl.replaceChildren.apply(taskListEl, parts);
    if (focused === undefined) return;
    taskListEl.querySelectorAll('[data-key]').forEach(function (el) {
      if (el.dataset.key === focused) el.focus({ preventScroll: true });
    });
  }

  function sheetButton(label, className, click) {
    var b = make('button', 'btn' + (className ? ' ' + className : ''), label);
    b.type = 'button';
    b.addEventListener('click', click);
    $('task-sheet-actions').appendChild(b);
    return b;
  }

  function fillSheet(title, text) {
    $('task-sheet-title').textContent = title;
    $('task-sheet-text').textContent = text;
    $('task-sheet-actions').textContent = '';
  }

  function taskSheet(pane, row) {
    var process = row.process;
    var title = taskPaneTitle(pane);
    var s = sessionByName(pane.name);
    fillSheet(taskLabel(process), title + ' · process ' + process.pid + ' · ' + taskCpu(process.cpu) + ' · ' + taskSize(process.memory_kb));
    treeEl.hidden = row.size < 2;
    treeOnEl.checked = false;
    $('task-tree-text').textContent = 'With everything it started (' + row.size + ')';
    TASK_ACTIONS.forEach(function (entry) {
      var action = entry[0];
      if (action === (process.paused ? 'pause' : 'continue')) return;
      var button = sheetButton(entry[1], action === 'force-end' ? 'danger' : '', function () {
        var whole = row.size > 1 && treeOnEl.checked;
        if (action === 'pause' || action === 'continue') { sheetEl.close(); taskAct(pane, process, action, whole); return; }
        askBefore(pane, process, action, whole, taskQuestion(action, process, { title: title, main: pane.main }, whole ? row.size : 1));
      });
      // Other signals would take effect only after the pause.
      button.disabled = !!(s && s.paused) && action !== 'end' && action !== 'force-end';
    });
    sheetButton('Cancel', '', function () { sheetEl.close(); });
    if (!sheetEl.open) sheetEl.showModal();
  }

  function askBefore(pane, process, action, whole, question) {
    fillSheet(question.title, question.text);
    treeEl.hidden = true;
    if (question.offerFreeze) sheetButton('Freeze the pane', '', function () { sheetEl.close(); setFrozen(pane.name, true); });
    sheetButton(question.confirm, 'danger', function () { sheetEl.close(); taskAct(pane, process, action, whole); });
    sheetButton('Cancel', '', function () { sheetEl.close(); }).focus();
  }

  function taskAct(pane, process, action, whole) {
    if (!ready) { taskNotice("Amber isn't connected right now. Nothing was done."); return; }
    var id = ++taskId;
    taskWaiting[id] = {
      label: taskLabel(process),
      timer: setTimeout(function () { taskDone(id, "Amber didn't answer. Check whether it worked."); }, TASK_ANSWER_MS)
    };
    send({ t: 'task-action', id: id, name: pane.name, pid: process.pid, startTime: process.start_time, wholeTree: whole, action: action });
  }

  function taskDone(id, error) {
    var waiting = taskWaiting[id];
    if (!waiting) return;
    clearTimeout(waiting.timer);
    delete taskWaiting[id];
    if (error) taskNotice(waiting.label + ': ' + error);
    askTasks();
  }

  $('tasks-open').addEventListener('click', showTasks);
  $('tasks-back').addEventListener('click', function () {
    if (history.state && history.state.amberTasks) history.back();
    else leaveTasks();
  });
  // A tap beside the sheet closes it.
  sheetEl.addEventListener('click', function (ev) { if (ev.target === sheetEl) sheetEl.close(); });
  taskListEl.addEventListener('pointerdown', function () { taskHeld = true; });
  ['pointerup', 'pointercancel'].forEach(function (type) {
    window.addEventListener(type, function () { taskHeld = false; });
  });
  document.addEventListener('visibilitychange', function () { if (!document.hidden) askTasks(); });

  /* ---------- terminal ---------- */

  // The open session's live pty grid, or null when the server didn't report it.
  function serverGeom(name) {
    var s = sessions.filter(function (x) { return x.name === name; })[0];
    return s && s.cols && s.rows ? [s.cols, s.rows] : null;
  }

  // Match xterm to the pty's grid. `term.resize` is local xterm state only —
  // the browser protocol has no resize message, so this can never reach the pty.
  // Re-runs on every `sessions` push, so a divider drag in the desktop app is
  // followed here instead of silently corrupting the render.
  function syncGeom() {
    if (!term || !open) return;
    var srv = serverGeom(open);
    var g = srv || GEOMS[geomIdx];
    $('geom').hidden = !!srv; // the manual cycler is an override, not a setting
    if (term.cols !== g[0] || term.rows !== g[1]) term.resize(g[0], g[1]);
    applyScale();
  }

  function ensureTerm() {
    if (term) return term;
    var g = serverGeom(open) || GEOMS[geomIdx] || GEOMS[0];
    term = new window.Terminal({
      cols: g[0], rows: g[1],
      fontFamily: "'SF Mono','Menlo','DejaVu Sans Mono','Consolas',monospace",
      fontSize: 13,
      lineHeight: 1.1,
      theme: THEME,
      cursorBlink: true,
      scrollback: 5000,
      allowProposedApi: true,
      // No WebGL addon (mobile GPU variance) — xterm's DOM renderer is fine here.
    });
    // Match modern TUI cell widths (notably emoji-presentation sequences such
    // as ❤️). Without this, OpenTUI's absolute-column diffs leave stale glyphs.
    term.loadAddon(new window.UnicodeGraphemesAddon.UnicodeGraphemesAddon());
    term.open(hostEl);
    term.attachCustomWheelEventHandler(function () { return !claudeFullscreen() || reportsWheel(); });
    // Input path: raw bytes, BINARY frame. Sticky Ctrl applies here too, so the
    // phone keyboard's next letter gets modified after tapping Ctrl.
    term.onData(function (d) {
      // The soft keyboard already shifts typed characters; just drop the latch.
      if (shiftSticky) setShift(false);
      if (ctrlSticky) {
        setCtrl(false);
        var b = ctrlByte(d);
        if (b !== null) { sendBytes(new Uint8Array([b])); return; }
      }
      sendBytes(ENC.encode(d));
    });
    term.onBinary(function (d) {
      var a = new Uint8Array(d.length);
      for (var i = 0; i < d.length; i++) a[i] = d.charCodeAt(i) & 255;
      sendBytes(a);
    });
    return term;
  }

  // Fit-to-width baseline × user zoom, applied as a CSS transform on the stage.
  // The terminal keeps its real cell geometry (cols/rows never change with the
  // screen) — only its rendered size changes, so the pty is never touched.
  // A transform doesn't affect layout, so #sizer carries the scaled box and
  // #screen pans when the user zooms past fit-width.
  function applyScale() {
    if (!term || !term.element) return;
    // The true content box is `.xterm-screen` (cols×rows of cells); the `.xterm`
    // element itself is a block that shrinks to whatever the container gives it,
    // which would clip the right-hand columns.
    var scr = term.element.querySelector('.xterm-screen');
    var w = (scr ? scr.offsetWidth : term.element.offsetWidth) + XTERM_PAD * 2;
    var h = (scr ? scr.offsetHeight : term.element.offsetHeight) + XTERM_PAD * 2;
    if (!w || !h) return;
    stageEl.style.width = w + 'px';
    stageEl.style.height = h + 'px';
    // Fit-to-width SHRINKS a grid too wide for the screen; it must never
    // MAGNIFY one that already fits. This started as a phone-only client, where
    // fit-width is always < 1 and the clamp is invisible. On a laptop it
    // inverts: an 80-col session is ~640px natural against a 1440px viewport,
    // so the old unclamped `clientWidth / w` blew it up 2.25x and the text came
    // out huge. Cap the baseline at 1 = natural cell size; `zoom` is still the
    // user's override in both directions.
    var scale = Math.min(screenEl.clientWidth / w, 1) * zoom;
    stageEl.style.transform = 'scale(' + scale + ')';
    sizerEl.style.width = w * scale + 'px';
    sizerEl.style.height = h * scale + 'px';
    // Centring is already handled by `#sizer { margin: auto }` in style.css.
  }

  function setZoom(z) {
    zoom = Math.max(0.4, Math.min(4, z));
    localStorage.setItem('amber.zoom', String(zoom));
    applyScale();
  }

  function setCtrl(on) {
    ctrlSticky = on;
    ctrlBtn.setAttribute('aria-pressed', on ? 'true' : 'false');
    ctrlBtn.classList.toggle('on', on);
  }

  function setShift(on) {
    shiftSticky = on;
    if (shiftBtn) {
      shiftBtn.setAttribute('aria-pressed', on ? 'true' : 'false');
      shiftBtn.classList.toggle('on', on);
    }
  }

  function openSession(name, trigger) {
    if (!ready || !sessionByName(name)) { banner('Reconnect to open this session.', 'warn'); return; }
    lastTrigger = trigger;
    history.pushState({ amberFixedGrid: true }, '');
    generation++;
    open = name;
    needsOpen = false;
    freshBacklog = true;
    ensureTerm();
    term.reset();
    setReady(ready);
    term.textarea.setAttribute('aria-label', 'Terminal ' + sessionTitle(sessionByName(name)));
    titleEl.textContent = sessionTitle(sessionByName(name)) || name;
    viewList.hidden = true;
    viewTerm.hidden = false;
    send({ t: 'focus', name: name });
    send({ t: 'open', name: name });
    syncGeom();
    term.focus();
  }

  function leave() {
    generation++;
    needsOpen = false;
    if (open) send({ t: 'close', name: open });
    open = null;
    setCtrl(false); setShift(false);
    viewTerm.hidden = true;
    viewList.hidden = false;
    if (lastTrigger && lastTrigger.isConnected) lastTrigger.focus({ preventScroll: true });
    else filterEl.focus({ preventScroll: true });
  }

  /* ---------- socket ---------- */

  function send(obj) {
    if (ws && ws.readyState === 1) ws.send(JSON.stringify(obj));
  }
  function sendBytes(bytes) {
    if (open && ready && term && !term.options.disableStdin && ws && ws.readyState === 1) ws.send(bytes);
  }

  // Image paste targets mirror the server (all-terminal image paste): any live
  // pane whose supervisor is not suspended. The server 404s anything else
  // (dead/unknown session), and the button surfaces that error.
  function isImagePasteTarget(name) {
    var s = sessionByName(name);
    return !!s && s.run_state !== 'suspended';
  }

  // Paste through the same onData -> socket path every keystroke uses, so
  // bracketed-paste negotiation is honored. A supervised Pi pane whose startup
  // mode was evicted from the capped backlog never negotiated it here, so its
  // editor is framed explicitly (same as terminalClipboard.ts).
  function pasteText(text) {
    if (!term || !text) return;
    var s = sessionByName(open);
    var bracketed = !!(term.modes && term.modes.bracketedPasteMode);
    if (s && s.kind === 'pi' && !bracketed) sendBytes(ENC.encode(bracketWrap(text)));
    else term.paste(text);
  }

  // Paste button: image first (uploaded for its host path, like the React
  // client), then text. Runs on a tap, so the async clipboard read is inside
  // the browser's transient-activation window. Falls back to a prompt where
  // the async API is unavailable or denied (plain http, permissions) — the
  // prompt's input still accepts a native long-press paste.
  function doPaste() {
    if (!open || !term) { banner('open a session first', 'warn'); return; }
    var request = generation;
    var target = open;
    function current() { return ready && generation === request && open === target && !term.options.disableStdin; }
    if (!current()) return;
    var nav = (typeof navigator !== 'undefined') ? navigator : null;
    var clip = nav && nav.clipboard ? nav.clipboard : null;
    if (!clip) {
      var manual = window.prompt('Paste text to send:');
      if (manual) pasteText(manual);
      term.focus();
      return;
    }
    void (async function () {
      try {
        if (isImagePasteTarget(open) && typeof clip.read === 'function') {
          var items;
          try { items = await clip.read(); } catch (e) { items = null; }
          if (!current()) return;
          if (items) {
            for (var i = 0; i < items.length; i++) {
              var item = items[i];
              var imageType = null;
              for (var j = 0; j < item.types.length; j++) {
                if (item.types[j].indexOf('image/') === 0) { imageType = item.types[j]; break; }
              }
              if (!imageType) continue;
              var blob = await item.getType(imageType);
              if (!current()) return;
              var r = await fetch('/api/clipboard-image?name=' + encodeURIComponent(target), {
                method: 'POST', credentials: 'same-origin',
                headers: { 'content-type': blob.type || 'application/octet-stream' },
                body: blob,
              });
              var body = await r.json().catch(function () { return null; });
              if (!current()) return;
              if (r.ok && body && body.ok === true && typeof body.path === 'string') {
                pasteText(body.path);
              } else {
                banner((body && body.error) || ('image paste failed (HTTP ' + r.status + ')'), 'warn');
              }
              term.focus();
              return;
            }
          }
        }
      } catch (e) { /* fall through to the text path below */ }
      try {
        var text = await clip.readText();
        if (!current()) return;
        if (text) pasteText(text);
        else banner('clipboard is empty', 'warn');
      } catch (e) {
        if (!current()) return;
        var fallback = window.prompt('Paste text to send:');
        if (fallback) pasteText(fallback);
      }
      term.focus();
    })();
  }

  /* ---------- pane gestures ---------- */
  // create/kill/move/set-title/suspend/resume are the ONLY browser messages the server
  // accepts (Task 4's whitelist in web.rs); everything else it silently
  // ignores. Deliberately no `resize` here and none is ever added — a pty's
  // winsize is shared with the desktop app's panes.

  function control(obj) {
    var name = obj.t === 'create' ? null : obj.name || obj.from;
    if (!ready || !ws || ws.readyState !== 1 || (name && !sessionByName(name))) {
      banner('Action not sent. Check the connection and session.', 'warn');
      return;
    }
    send(obj);
  }

  // Keep the embedded client aligned with Rust/TS: Unicode White_Space edges
  // trim, U+FEFF stays, controls and titles over 120 UTF-8 bytes do not.
  function normalizeTitle(value) {
    if (typeof value !== 'string') return null;
    var title = value.replace(FRIENDLY_TITLE_EDGE_SPACE, '');
    if (!title || new TextEncoder().encode(title).length > 120 || /[\u0000-\u001f\u007f-\u009f]/.test(title)) return null;
    return title;
  }

  function titleKey(name, title) { return JSON.stringify([name, title]); }

  function trackTitle(name, title, requiresCreated) {
    var normalized = normalizeTitle(title);
    var raw = typeof title === 'string' ? title.replace(FRIENDLY_TITLE_EDGE_SPACE, '') : '';
    if (title !== null && normalized === null && raw) return;
    var key = titleKey(name, normalized);
    var previous = pendingTitle[key];
    if (previous) clearTimeout(previous.timer);
    var request = { name: name, title: normalized, created: !requiresCreated };
    request.timer = setTimeout(function () {
      if (pendingTitle[key] !== request) return;
      delete pendingTitle[key];
      banner('daemon does not support session titles; restart/update amber', 'warn');
    }, TITLE_ACK_TIMEOUT_MS);
    pendingTitle[key] = request;
  }

  function requestTitle(name, title) {
    trackTitle(name, title, false);
    control({ t: 'set-title', name: name, title: title });
  }

  function titleSet(name, title) {
    var normalized = normalizeTitle(title);
    var key = titleKey(name, normalized);
    var request = pendingTitle[key];
    if (!request || !request.created) return;
    clearTimeout(request.timer);
    delete pendingTitle[key];
  }

  function titleCreated(name) {
    Object.keys(pendingTitle).forEach(function (key) {
      if (pendingTitle[key].name === name) pendingTitle[key].created = true;
    });
  }

  // The tree is NEVER edited locally (core rule: the mosaic is server-driven,
  // per Task 5) — the server's next `sessions` push is the only thing that
  // adds, removes or moves a pane. `pending` only draws a placeholder tile so
  // a tap feels answered; it never touches `layout`.
  var pending = {};   // paneName -> expiry ms

  var CREATE_KINDS = { shell: 1, claude: 1, grok: 1, codex: 1, opencode: 1, hermes: 1, pi: 1 };

  function newPane(kind, cwd, title) {
    if (!ready) { banner('Reconnect before creating a session.', 'warn'); return; }
    // Mirrors the server's CREATE_KINDS check (web.rs) so a bad kind banners
    // instead of silently no-opping.
    if (!CREATE_KINDS[kind]) { banner('kind must be shell, claude, grok, codex, opencode, hermes or pi', 'warn'); return; }
    var name = paneName(curWs, curTab, freeOrd(curWs, curTab));
    pending[name] = Date.now() + 3000;
    if (title !== undefined) trackTitle(name, title, true);
    var create = { t: 'create', name: name, cwd: cwd, kind: kind };
    if (title !== undefined) create.title = title;
    control(create);
    renderList();
    setTimeout(function () {
      if (pending[name] && !sessionByName(name)) banner('Creation unconfirmed. Check Sessions before trying again.', 'warn');
      delete pending[name];
      renderList();
    }, 8000);
  }

  function killPane(name) { control({ t: 'kill', name: name }); }

  function movePane(name, ws, tab) {
    var p = parseName(name);
    if (!p) return;
    if (ws === p.ws && tab === p.tab) return; // no-op move: don't kill+respawn a live agent for nothing
    control({ t: 'move', from: name, to: paneName(ws, tab, freeOrd(ws, tab), p.id) });
  }

  // suspend/resume are refused server-side for anything that isn't an agent
  // kind; gated client-side too (see the `agent` check in `tile()`'s menu) so
  // the control is never even offered on a shell pane.
  function setFrozen(name, frozen) {
    control({ t: frozen ? 'suspend' : 'resume', name: name });
  }

  $('pause-continue').addEventListener('click', function () {
    var row = open && sessionByName(open);
    if (!ready || !row || !row.paused) return;
    control({ t: 'resolve-pause', name: open, action: 'continue', since: row.paused.since });
  });

  function connect() {
    clearTimeout(reconnectTimer);
    var proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
    ws = new WebSocket(proto + '//' + location.host + '/ws');
    var link = ws;
    var requiresFreshness = false;
    function pauseUpstream() {
      setReady(false);
      banner('Session service unavailable. Input paused.', 'warn');
    }
    ws.binaryType = 'arraybuffer';
    ws.onmessage = function (ev) {
      if (link !== ws) return;
      if (typeof ev.data !== 'string') {
        if (!term || !open) return;
        if (freshBacklog) {
          freshBacklog = false;
          if (!ev.data.byteLength) return;
          term.reset();
          var replayTerm = term;
          var replayName = open;
          // Buffer state is accurate only after xterm finishes parsing replay.
          term.write(new Uint8Array(ev.data), function () {
            if (term !== replayTerm || open !== replayName) return;
            var bs = sessionByName(open);
            var state = bs && bs.run_state;
            if (state !== 'claude' && state !== 'suspend-failed') {
              var stopped = state === 'claude-retrying' || state === 'shell-fallback' ||
                state === 'suspended' || state === 'resource-suspended';
              if (stopped) {
                term.write(ALT_SCREEN_EXIT);
                term.write(MOUSE_RESET);
              } else {
                if (!altScreen()) term.write(MOUSE_RESET);
              }
            }
            applyScale();
          });
        } else {
          term.write(new Uint8Array(ev.data));
        }
        return;
      }
      var msg;
      try { msg = JSON.parse(ev.data); } catch (e) { return; }
      if (msg.t === 'backlog' && msg.name === open) {
        freshBacklog = true;
      }
      else if (msg.t === 'created') {
        titleCreated(msg.name);
      }
      else if (msg.t === 'titleSet') {
        titleSet(msg.name, msg.title);
      }
      else if (msg.t === 'tasks') {
        tasks = msg.report || null;
        tasksMissing = !!msg.unavailable;
        renderTasks();
      }
      else if (msg.t === 'task-action-done') {
        taskDone(msg.id, msg.error);
      }
      else if (msg.t === 'upstream' && msg.fresh === false) {
        requiresFreshness = true;
        pauseUpstream();
      }
      else if (msg.t === 'sessions') {
        if ('upstreamFresh' in msg) requiresFreshness = true;
        if (!Array.isArray(msg.sessions) || (requiresFreshness && msg.upstreamFresh !== true)) {
          pauseUpstream();
          if (!sessions.length && Array.isArray(msg.sessions) && msg.sessions.length) {
            sessions = msg.sessions;
            layout = msg.layout || null;
            renderList();
          }
          return;
        }
        sessions = msg.sessions; layout = msg.layout || null;
        attempt = 0;
        if (!ready) banner(null);
        setReady(true);
        if (open && !sessionByName(open)) {
          banner('This session is no longer available. Return to Sessions.', 'warn');
        } else if (open) {
          titleEl.textContent = sessionTitle(sessionByName(open)) || open;
          if (needsOpen) {
            needsOpen = false;
            freshBacklog = true;
            send({ t: 'open', name: open });
          }
        }
        renderList(); syncGeom();
      }
      else if (msg.t === 'exit') {
        if (msg.name === open && term) term.write('\r\n\x1b[33m[session exited: ' + msg.code + ']\x1b[0m\r\n');
      } else if (msg.t === 'error') {
        // `Hub::error_msg` (web.rs) broadcasts to EVERY connected client with
        // no correlation id — with two phones/tabs open, a gesture rejected
        // for one shows this toast on both. Accepted, out of scope here.
        if (msg.msg === 'daemon unreachable') {
          pauseUpstream();
          return;
        }
        banner(msg.msg || 'error', 'warn');
        setTimeout(function () { if (ready && ws === link && bannerEl.textContent === msg.msg) banner(''); }, 6000);
      }
    };

    ws.onclose = function () {
      if (link !== ws) return;
      setReady(false);
      needsOpen = !!open;
      var d = backoffMs(attempt++);
      banner('Disconnected — reconnecting…', 'warn');
      reconnectTimer = setTimeout(connect, d);
    };
    ws.onerror = function () { try { link.close(); } catch (e) {} };
  }

  /* ---------- wiring ---------- */

  filterEl.addEventListener('input', function () {
    filterQuery = filterEl.value || '';
    if (filterQuery.trim()) {
      wsBarEl.hidden = tabBarEl.hidden = mosaicEl.hidden = true;
      listEl.hidden = false;
      renderFlatList();
    } else {
      renderList();
    }
  });
  $('back').addEventListener('click', function () {
    if (history.state && history.state.amberFixedGrid) history.back();
    else leave();
  });
  window.addEventListener('popstate', function () {
    if (open) leave();
    if (!tasksEl.hidden) leaveTasks();
  });
  $('guide').addEventListener('click', function () {
    window.alert('This view keeps the host grid. Open /app for Amber Pocket, where Focus can resize it. Search by # or branch. Swipe with two fingers to scroll. Use Page Up and Page Down in full-screen apps. Ctrl applies to the next key. Back leaves the process running.');
  });
  $('zoom-in').addEventListener('click', function () { setZoom(zoom * 1.25); });
  $('zoom-out').addEventListener('click', function () { setZoom(zoom / 1.25); });

  // Override cycler — only reachable when the server didn't report a pty size.
  function setGeom(i) {
    geomIdx = i % GEOMS.length;
    localStorage.setItem('amber.geom', String(geomIdx));
    $('geom').textContent = 'size ' + GEOMS[geomIdx][0] + '×' + GEOMS[geomIdx][1];
    syncGeom();
  }
  $('geom').addEventListener('click', function () { setGeom(geomIdx + 1); });
  setGeom(geomIdx);

  $('keybar').addEventListener('click', function (ev) {
    var btn = ev.target.closest ? ev.target.closest('.key') : null;
    if (!btn) return;
    var key = btn.getAttribute('data-key');
    if (key === 'ctrl') { setCtrl(!ctrlSticky); if (term) term.focus(); return; }
    if (key === 'shift') { setShift(!shiftSticky); if (term) term.focus(); return; }
    if (key === 'paste') { setCtrl(false); setShift(false); doPaste(); return; }
    var appMode = !!(term && term.modes && term.modes.applicationCursorKeysMode);
    var s = keyBytes(key, appMode, ctrlSticky, shiftSticky);
    if (s) sendBytes(ENC.encode(s));
    if (key !== 'ctrl') setCtrl(false);
    setShift(false);
    // Paging should preserve focus without bringing up a closed keyboard.
    if (term && key !== 'page-up' && key !== 'page-down') term.focus();
  });
  // Keep taps on the key bar from stealing focus (which would close the phone
  // keyboard between every keypress).
  $('keybar').addEventListener('mousedown', function (ev) { ev.preventDefault(); });

  /* ---------- touch scrolling ---------- */

  // Vertical drags move the normal scrollback or drive the full-screen app.
  // Claude needs mouse wheel reports because arrows recall previous prompts.
  // Horizontal drags are left alone so #screen keeps panning when zoomed in.
  // Safari exposes pinch as gesture events and other desktop browsers expose
  // trackpad pinch as Ctrl+wheel. Keep both out of the terminal.
  function preventPinch(ev) { ev.preventDefault(); }
  screenEl.addEventListener('gesturestart', preventPinch, { passive: false });
  screenEl.addEventListener('gesturechange', preventPinch, { passive: false });
  screenEl.addEventListener('wheel', function (ev) {
    if (!ev.ctrlKey) return;
    ev.preventDefault();
    ev.stopPropagation();
  }, { capture: true, passive: false });

  var FLICK_DECAY = 0.94;        // per frame; ~1s of glide from a fast flick
  var FLICK_MIN_LINES = 0.15;    // stop when a frame moves less than this
  var touch = null, flick = 0, flickAcc = 0, flickTimer = null;

  function cellPx() {
    if (!term || !term.element) return 0;
    var scr = term.element.querySelector('.xterm-screen');
    return scr ? scr.getBoundingClientRect().height / term.rows : 0;
  }

  function altScreen() {
    return !!(term && term.buffer && term.buffer.active && term.buffer.active.type === 'alternate');
  }

  function claudeFullscreen() {
    var session = sessionByName(open);
    return !!(session && session.kind === 'claude' && altScreen());
  }

  function reportsWheel() {
    var mode = term.modes.mouseTrackingMode;
    return mode === 'vt200' || mode === 'drag' || mode === 'any';
  }

  // Positive `lines` scrolls DOWN (towards newer output), matching wheel sign.
  function scrollLines(lines, point) {
    if (!term || !lines) return;
    if (!altScreen()) { term.scrollLines(lines); return; }
    var n = Math.min(Math.abs(lines), 24);
    var claude = claudeFullscreen();
    if (point && (claude || (touch && touch.fingers === 2)) && reportsWheel()) {
      for (var i = 0; i < n; i++) {
        term.element.dispatchEvent(new WheelEvent('wheel', {
          clientX: point.clientX, clientY: point.clientY,
          deltaMode: WheelEvent.DOM_DELTA_LINE, deltaY: Math.sign(lines), cancelable: true
        }));
      }
      return;
    }
    if (claude) return; // PgUp/PgDn work without mouse reporting.
    var appMode = !!(term.modes && term.modes.applicationCursorKeysMode);
    var seq = arrowSeq(lines > 0 ? 'down' : 'up', appMode, false);
    sendBytes(ENC.encode(seq.repeat(n)));
  }

  function stopFlick() {
    if (flickTimer) { cancelAnimationFrame(flickTimer); flickTimer = null; }
    flick = 0;
    flickAcc = 0;
  }

  // Glide after a flick: `flick` is lines-per-frame, decaying; fractional
  // leftovers accumulate in `flickAcc` so slow tails still move a line now and
  // then instead of stalling.
  function runFlick() {
    flickTimer = null;
    if (Math.abs(flick) < FLICK_MIN_LINES) { flick = 0; flickAcc = 0; return; }
    flickAcc += flick;
    var whole = flickAcc > 0 ? Math.floor(flickAcc) : Math.ceil(flickAcc);
    if (whole) { flickAcc -= whole; scrollLines(whole); }
    flick *= FLICK_DECAY;
    flickTimer = requestAnimationFrame(runFlick);
  }

  // Use the midpoint so a change in finger spacing can't scroll the terminal.
  function touchPoint(touches) {
    var first = touches[0];
    if (!first || !screenEl.contains(first.target)) return null;
    if (touches.length === 1) return first;
    var second = touches[1];
    if (touches.length !== 2 || !second || !screenEl.contains(second.target)) return null;
    return { clientX: (first.clientX + second.clientX) / 2, clientY: (first.clientY + second.clientY) / 2 };
  }

  screenEl.addEventListener('touchstart', function (ev) {
    stopFlick();
    var t = touchPoint(ev.touches);
    touch = t && {
      fingers: ev.touches.length, x: t.clientX, y: t.clientY, last: t.clientY,
      acc: 0, axis: null, t: Date.now(), v: 0
    };
    if (touch && touch.fingers === 2 && ev.cancelable) ev.preventDefault();
  }, { passive: false });

  screenEl.addEventListener('touchmove', function (ev) {
    if (!touch) return;
    // A change in contacts ends this client's ownership of the sequence.
    if (ev.touches.length !== touch.fingers) { touch = null; return; }
    var t = touchPoint(ev.touches);
    if (!t) return;
    // The terminal boundary owns a gesture that started here: stop the move
    // ahead of xterm's document gesture handler so it cannot also translate
    // the drag (arrows or wheel reports) on top of scrollLines.
    ev.stopPropagation();
    var dx = t.clientX - touch.x, dy = t.clientY - touch.y;
    // Lock the axis once, on the first meaningful movement: vertical scrolls the
    // terminal, horizontal stays a native pan of #screen.
    if (!touch.axis && (Math.abs(dx) > 6 || Math.abs(dy) > 6)) {
      touch.axis = Math.abs(dy) > Math.abs(dx) ? 'y' : 'x';
    }
    if (touch.axis !== 'y') return;
    var cell = cellPx();
    if (!cell) return;
    if (ev.cancelable) ev.preventDefault(); // don't also pan/rubber-band the page
    var step = t.clientY - touch.last;
    touch.last = t.clientY;
    var now = Date.now(), dt = Math.max(1, now - touch.t);
    touch.t = now;
    touch.v = (-step / cell) / dt * 16; // lines per frame, for the flick
    // Dragging the content DOWN reveals older output -> scroll up.
    touch.acc += -step / cell;
    var whole = touch.acc > 0 ? Math.floor(touch.acc) : Math.ceil(touch.acc);
    if (whole) { touch.acc -= whole; scrollLines(whole, t); }
  }, { passive: false });

  screenEl.addEventListener('touchend', function (ev) {
    // A locked gesture is ours: keep xterm from adding inertia arrows.
    if (touch && touch.axis) ev.stopPropagation();
    if (!claudeFullscreen() && touch && touch.fingers === 1 && touch.axis === 'y' && Math.abs(touch.v) > 0.4) {
      flick = Math.max(-6, Math.min(6, touch.v));
      flickTimer = requestAnimationFrame(runFlick);
    }
    touch = null;
  }, { passive: true });
  screenEl.addEventListener('touchcancel', function (ev) {
    if (touch && touch.axis) ev.stopPropagation();
    touch = null; stopFlick();
  }, { passive: true });
  // Losing the window mid-gesture releases ownership like a cancel.
  window.addEventListener('blur', function () { touch = null; stopFlick(); });

  // Trackpad/mouse wheel (desktop browser hitting the same UI): xterm handles
  // the wheel itself on the normal screen, but the transform-scaled host can
  // swallow it, so route it through the same path.
  screenEl.addEventListener('wheel', function (ev) {
    if (claudeFullscreen()) return; // xterm handles the negotiated mouse report.
    var cell = cellPx();
    if (!term || !cell) return;
    if (ev.cancelable) ev.preventDefault();
    var px = ev.deltaMode === 1 ? ev.deltaY * cell : ev.deltaY;
    var lines = px / cell;
    var whole = lines > 0 ? Math.ceil(lines) : Math.floor(lines);
    if (whole) scrollLines(whole);
  }, { passive: false });

  window.addEventListener('resize', applyScale);
  window.addEventListener('orientationchange', function () { setTimeout(applyScale, 150); });

  /* ---------- boot: fragment token -> cookie ---------- */

  var retries = 0;
  function retryBoot() {
    if (retries++ < 3) {
      banner('Server unreachable. Retrying…', 'warn');
      setTimeout(boot, 2000);
    } else banner('Cannot reach Amber. Check the host, then reload.', 'warn');
  }
  async function boot() {
    var m = /[#&]t=([^&]+)/.exec(location.hash || '');
    if (m) {
      try {
        await fetch('/api/auth', {
          method: 'POST', body: decodeURIComponent(m[1]), credentials: 'same-origin'
        });
      } catch (e) { /* fall through to the probe below */ }
      // The token must never reach history (or a screenshot of the URL bar).
      history.replaceState(null, '', location.pathname + location.search);
    }
    var r;
    try {
      r = await fetch('/api/sessions', { credentials: 'same-origin' });
    } catch (e) {
      retryBoot();
      return;
    }
    if (r.status === 401 || r.status === 403) {
      banner('Open Remote access on the host and scan a fresh link in this browser.', 'error');
      return;
    }
    if (r.status === 429) { banner('Too many attempts. Wait, then reload.', 'warn'); return; }
    if (!r.ok) { retryBoot(); return; }
    try {
      var d = await r.json();
      if (!d || !Array.isArray(d.sessions)) { retryBoot(); return; }
      sessions = d.sessions;
      layout = d.layout || null;
      if (d.upstreamFresh === false) banner('Showing last known sessions. Input paused.', 'warn');
    } catch (e) { retryBoot(); return; }
    renderList();
    connect();
  }
  boot();
}

if (typeof document !== 'undefined') {
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', main);
  else main();
}
