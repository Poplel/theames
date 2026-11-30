// Theames bootstrap: a content script of the Theames extension, in every Teams page. Sets up the
// page->Theames bridge, the "..." menu item and the theme-manager panel. Idempotent.
// Talks to Theames through window.__theamesSend (shim.js -> the extension's encrypted channel);
// replies arrive via window.__theamesOnResponse.
(function () {
  // Self-cleaning: if a previous bootstrap ran on this page, tear down its
  // listeners and UI before setting up again. This prevents stale handlers from
  // stacking (e.g. across soft reloads) and racing each other.
  if (window.__theamesCleanup) { try { window.__theamesCleanup(); } catch (e) {} }
  window.__theamesBootstrapped = true;

  var listeners = [];
  var menuWatchers = []; // [menu, observer] for each "..." flyout we keep our item in
  function on(target, type, fn, capture) {
    target.addEventListener(type, fn, capture);
    listeners.push([target, type, fn, capture]);
  }
  window.__theamesCleanup = function () {
    listeners.forEach(function (l) { try { l[0].removeEventListener(l[1], l[2], l[3]); } catch (e) {} });
    listeners = [];
    var p = document.getElementById('theames-panel');
    if (p) p.remove();
    var up = document.getElementById('theames-update-prompt');
    if (up) up.remove();
    if (promptTimer) { clearTimeout(promptTimer); promptTimer = null; }
    window.__theamesFlyoutHooked = false;
    // Stop re-adding our "..." menu item and take it out (also what uninstalling relies on).
    menuWatchers.forEach(function (w) { try { w[1].disconnect(); } catch (e) {} w[0].__theamesObserved = false; });
    menuWatchers = [];
    [].forEach.call(document.querySelectorAll('[data-tid="theames-menu-item"]'), function (n) { n.remove(); });
    // Stop every running mod and the transparency sweep too. The next bootstrap
    // starts with an empty activeMods, so anything left running here would be
    // orphaned and stack with its re-enabled copy (duplicate overlays, fighting
    // observers = flicker).
    Object.keys(activeMods).forEach(disableMod);
    wantedMods = {};
    setTransparency(false);
  };

  var pending = {};
  var seq = 0;

  window.__theamesOnResponse = function (raw) {
    try {
      var msg = JSON.parse(raw);
      var p = pending[msg.id];
      if (!p) return;
      delete pending[msg.id];
      if (msg.ok) p.resolve(msg.data);
      else p.reject(new Error(msg.error || 'theames error'));
    } catch (e) {
      console.error('[theames] bad response', e);
    }
  };

  function req(action, payload) {
    return new Promise(function (resolve, reject) {
      if (typeof window.__theamesSend !== 'function') {
        reject(new Error('theames bridge unavailable'));
        return;
      }
      var id = ++seq;
      pending[id] = { resolve: resolve, reject: reject };
      window.__theamesSend(JSON.stringify({ id: id, action: action, payload: payload || null }));
    });
  }
  window.__theamesReq = req;

  // ---- Theme runtime (reversible) ----------------------------------------
  // Styles live in their own <style> elements (swap/remove freely). Mods are
  // arbitrary JS, so when a mod is enabled we record what it adds — DOM nodes,
  // observers, timers — and undo exactly that when it's disabled. No reloads.
  var activeMods = {}; // ref -> { nodes, observers, intervals, timeouts, ourObs }

  // Unchanged CSS is left alone: rewriting a <style> makes Teams restyle its whole page (thousands of
  // nodes), and the theme is re-applied on every page each time anything in the panel changes.
  function setStyle(id, css) {
    var s = document.getElementById(id);
    if (!css) { if (s) s.remove(); return; }
    if (s && s.textContent === css) return;
    if (!s) { s = document.createElement('style'); s.id = id; }
    s.textContent = css;
    (document.head || document.documentElement).appendChild(s);
  }

  // Mods are files of the Theames extension that the browser injects (see shim.js): this page
  // only says which mods (and which exact versions) it wants. Each injected file calls
  // __theamesRunMod(name, hash, fn); anything this page didn't ask for is ignored.
  var wantedMods = {}; // ref -> 'sha:<hash>'
  function enableMod(mod) {
    if (activeMods[mod.name]) return;
    wantedMods[mod.name] = mod.source;
  }
  window.__theamesRunMod = function (name, hash, fn) {
    if (wantedMods[name] !== 'sha:' + hash || activeMods[name]) return;
    runTracked(name, 'sha:' + hash, fn);
  };

  function runTracked(name, source, fn) {
    var tracked = { nodes: [], observers: [], intervals: [], timeouts: [], source: source };
    var RealMO = window.MutationObserver;
    var RealSI = window.setInterval;
    var RealST = window.setTimeout;

    // Record nodes the mod inserts. Only the mod's SYNCHRONOUS additions count: JS is
    // single-threaded, so while it runs nothing else (React!) can add nodes. Watching longer
    // would also record Teams' own nodes and delete them on disable.
    tracked.ourObs = new RealMO(function () {});
    tracked.ourObs.observe(document.documentElement, { childList: true, subtree: true });

    // Record observers/timers the mod creates so they can be stopped later.
    window.MutationObserver = function (cb) { var o = new RealMO(cb); tracked.observers.push(o); return o; };
    window.setInterval = function () { var id = RealSI.apply(window, arguments); tracked.intervals.push(id); return id; };
    window.setTimeout = function () { var id = RealST.apply(window, arguments); tracked.timeouts.push(id); return id; };

    // Expose the background for old-style mods that reference it as a global.
    window.imageBase64Background = window.__theame.background || '';
    try { fn.call(window); } catch (e) { console.error('[theames] mod ' + name + ' failed', e); }

    window.MutationObserver = RealMO;
    window.setInterval = RealSI;
    window.setTimeout = RealST;
    tracked.ourObs.takeRecords().forEach(function (m) {
      for (var i = 0; i < m.addedNodes.length; i++) {
        if (m.addedNodes[i].nodeType === 1) tracked.nodes.push(m.addedNodes[i]);
      }
    });
    tracked.ourObs.disconnect();
    activeMods[name] = tracked;
  }

  function disableMod(name) {
    var t = activeMods[name];
    if (!t) return;
    try { t.ourObs.disconnect(); } catch (e) {}
    t.observers.forEach(function (o) { try { o.disconnect(); } catch (e) {} });
    t.intervals.forEach(function (id) { clearInterval(id); });
    t.timeouts.forEach(function (id) { clearTimeout(id); });
    t.nodes.forEach(function (n) { try { if (n.parentNode) n.parentNode.removeChild(n); } catch (e) {} });
    delete activeMods[name];
  }

  // ---- Core transparency ---------------------------------------------------
  // Teams paints opaque surfaces with literal colours, so a background on <body> is
  // invisible unless they're cleared. Backgrounds opt in via the manifest
  // (`transparent`, default true). CSS clears known containers; a sweep tags other
  // surfaces by their computed colour. Tags are an attribute, inert once the style
  // is removed, so turning it off is fully reversible.
  var CLEAR_ATTR = 'data-theames-clear';
  var SURFACES = {
    'rgb(31, 31, 31)': 1, 'rgb(20, 20, 20)': 1, 'rgb(26, 26, 26)': 1, 'rgba(26, 26, 26, 0.5)': 1,
    'rgb(41, 41, 41)': 1, 'rgb(24, 24, 24)': 1, 'rgb(36, 36, 36)': 1, 'rgb(15, 15, 15)': 1, 'rgb(25, 25, 25)': 1
  };
  // Never cleared: Theames' own UI (ids "theames-…", e.g. mod panels, which often borrow Teams' colours) and
  // Teams' pop-up surfaces (menus, popovers, dialogs, dropdown lists, tooltips) - they float over content, so
  // cleared they are unreadable. A theme can still restyle them (Aurora makes them frosted glass).
  // Pop-ups: only the surface itself keeps its colour (the grey inside - menu items etc. - is cleared as
  // usual, so a theme that frosts the surface gets clean glass, and one that doesn't still looks like Teams).
  var KEEP = '[data-tid="chat-pane-message"],[data-tid="ckeditor"],[id^="theames-"]';
  // (Fluent v9 .fui-* and the older v0 .ui-*; v0 pop-ups paint on .ui-popup__content__content.)
  var KEEP_SELF = '.fui-MenuPopover,.fui-PopoverSurface,.fui-DialogSurface,.fui-Listbox,.fui-Tooltip__content,' +
    '.ui-popup__content__content,.ui-dialog,.ui-tooltip__content,.ui-dropdown__items-list';
  var TRANSPARENCY_CSS =
    '[data-tid="slot-measurer"],[data-tid^="app-layout-area--"]{background:transparent!important;background-color:transparent!important}' +
    '[' + CLEAR_ATTR + ']{background:transparent!important;background-color:transparent!important}';

  /** An opaque, neutral (grey), dark colour: what Teams paints its surfaces with in the dark theme. */
  function isSurfaceColour(c) {
    var m = /^rgba?\((\d+), (\d+), (\d+)(?:, ([\d.]+))?\)$/.exec(c || '');
    if (!m) return false;
    var r = +m[1], g = +m[2], b = +m[3], a = m[4] == null ? 1 : +m[4];
    return a >= 0.5 && Math.max(r, g, b) - Math.min(r, g, b) <= 8 && Math.max(r, g, b) <= 70;
  }
  // Big elements only (a strip at least 30% of the window long, or 2% of its area), outside pop-ups
  // and Theames' own UI, so a small dark badge or button never teaches a colour.
  function isBig(el) {
    var vw = window.innerWidth, vh = window.innerHeight, r = el.getBoundingClientRect();
    if (!r.width || !r.height) return false;
    return (r.width >= vw * 0.3 && r.height >= 24) || (r.height >= vh * 0.3 && r.width >= 24) || r.width * r.height >= vw * vh * 0.02;
  }
  /** Learn `c` from `el` if it's a surface colour on a big element. True when it was learned. */
  function learnFrom(el, c) {
    if (SURFACES[c] || !isSurfaceColour(c) || el.closest(KEEP_SELF) || !isBig(el)) return false;
    SURFACES[c] = 1;
    console.log('[theames] learned surface colour', c);
    return true;
  }
  function learnSurfaces() {
    var all = document.body ? document.body.getElementsByTagName('*') : [];
    for (var i = 0; i < all.length && i < 20000; i++) {
      if (!all[i].closest(KEEP)) learnFrom(all[i], getComputedStyle(all[i]).backgroundColor);
    }
  }

  function setTransparency(on) {
    var st = window.__theamesTransp;
    // Already on: keep the running sweep. Re-sweeping the whole page on every apply (each slider tick in the
    // panel) read the computed style of every element in Teams.
    if (on && st && document.getElementById('theames-transparency')) return;
    if (st) {
      try { st.obs.disconnect(); } catch (e) {}
      if (st.resweep) clearTimeout(st.resweep);
      document.removeEventListener('transitionend', st.onEnd, true);
      window.__theamesTransp = null;
    }
    var style = document.getElementById('theames-transparency');
    if (!on) {
      if (style) style.remove();
      document.documentElement.removeAttribute('data-theames-transparent');
      [].forEach.call(document.querySelectorAll('[' + CLEAR_ATTR + ']'), function (n) { n.removeAttribute(CLEAR_ATTR); });
      return;
    }
    // The browser extension (Teams on the web, where some surfaces use other greys than the desktop
    // app): also learn the page's own surface colours, from the opaque, neutral, dark backgrounds of
    // its big layout elements, before the CSS below clears any of them.
    if (window.__theamesAdaptiveSurfaces) learnSurfaces();
    if (!style) { style = document.createElement('style'); style.id = 'theames-transparency'; }
    style.textContent = TRANSPARENCY_CSS;
    (document.head || document.documentElement).appendChild(style);
    // For theme CSS / mods that want to style differently over a see-through background.
    document.documentElement.setAttribute('data-theames-transparent', '');

    // Adaptive (the extension): Teams on the web builds parts of the page late (the chat list, the app
    // bar), so colours are also learned from every element the sweep meets, now and as Teams adds them.
    var adaptive = !!window.__theamesAdaptiveSurfaces;
    function tag(el) {
      if (el.hasAttribute(CLEAR_ATTR) || el.matches(KEEP_SELF)) return;
      var c = getComputedStyle(el).backgroundColor;
      if (SURFACES[c] || (adaptive && learnFrom(el, c))) el.setAttribute(CLEAR_ATTR, '');
    }
    // Walks the subtree but skips KEEP subtrees entirely (one closest() for the root, then pruning).
    function sweep(root) {
      if (root.nodeType !== 1 || root.closest(KEEP)) return;
      var walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT, {
        acceptNode: function (n) { return n.matches(KEEP) ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_ACCEPT; }
      });
      for (var n = root; n; n = walker.nextNode()) tag(n);
    }
    // The whole body, not just the app layout: pop-ups render in portals next to it.
    var layout = document.body;
    sweep(layout);
    var queued = [], raf = false;
    var obs = new MutationObserver(function (muts) {
      muts.forEach(function (m) {
        for (var i = 0; i < m.addedNodes.length; i++) if (m.addedNodes[i].nodeType === 1) queued.push(m.addedNodes[i]);
      });
      if (raf || !queued.length) return;
      raf = true;
      requestAnimationFrame(function () {
        raf = false;
        var q = queued; queued = [];
        q.forEach(function (n) { if (document.contains(n)) sweep(n); });
      });
    });
    obs.observe(layout, { childList: true, subtree: true });
    // Adaptive: surfaces can also turn grey without being added (Teams swaps classes as it finishes
    // loading), so sweep the page again when idle: every 3 s for the first minute, then every 20 s.
    var resweep = null;
    if (adaptive) {
      var started = Date.now();
      var again = function () {
        var idle = window.requestIdleCallback || function (f) { return setTimeout(f, 50); };
        idle(function () { if (window.__theamesTransp && window.__theamesTransp.resweep === resweep) sweep(layout); });
        resweep = setTimeout(again, Date.now() - started < 60000 ? 3000 : 20000);
        if (window.__theamesTransp) window.__theamesTransp.resweep = resweep;
      };
      resweep = setTimeout(again, 1000);
    }
    // Many Teams surfaces fade their background in (transition: all), so a fresh node can be swept before it
    // has reached its surface colour: check again when its background transition ends.
    var onEnd = function (e) {
      if (!/^background/.test(e.propertyName) || !e.target.closest || e.target.closest(KEEP)) return;
      tag(e.target);
    };
    document.addEventListener('transitionend', onEnd, true);
    window.__theamesTransp = { obs: obs, onEnd: onEnd, resweep: resweep };
  }

  function applyTheme(theme) {
    window.__theame = window.__theame || {};
    window.__theame.background = (theme && theme.background) || '';

    var bg = window.__theame.background;
    var bgColor = (theme && theme.background_color) || '';
    setStyle('theames-background', bgColor
      ? 'body{background:' + bgColor + '!important;background-attachment:fixed!important;}'
      : bg
        ? "body{background-image:linear-gradient(rgba(31,31,31,0.2),rgba(31,31,31,0.2)),url('" + bg + "')!important;background-size:cover!important;background-position:center!important;background-repeat:no-repeat!important;background-attachment:fixed!important;}"
        : '');
    setStyle('theames-chats', (theme && theme.chats) || '');
    setTransparency(!!(theme && (theme.background || theme.background_color) && theme.transparent));

    var want = {};
    (theme && theme.mods || []).forEach(function (m) { want[m.name] = m; });
    Object.keys(activeMods).forEach(function (name) { if (!want[name]) disableMod(name); });
    wantedMods = {};
    var files = [];
    (theme && theme.mods || []).forEach(function (m) {
      // A variable change makes a new version of the mod (new hash): restart it with that one.
      if (activeMods[m.name] && activeMods[m.name].source !== m.source) disableMod(m.name);
      enableMod(m);
      if (!activeMods[m.name] && m.file) files.push(m.file);
    });
    if (files.length && window.__theamesLoadMods) window.__theamesLoadMods(files);
  }

  // Several changes in a row each fetch the theme; replies can arrive out of order, so only the
  // newest fetch is applied (an older reply would briefly bring back what was just turned off).
  var applySeq = 0;
  window.__theamesApplyTheme = function () {
    var mine = ++applySeq;
    return req('getTheme').then(function (theme) { if (mine === applySeq) applyTheme(theme); })
      .catch(function (e) { console.error('[theames] applyTheme', e); });
  };

  // ---- UI -----------------------------------------------------------------
  var PANEL_ID = 'theames-panel';
  var MENU_SELECTOR = '[data-tid="more-options-menu-content"]';
  var TRIGGER_SELECTOR = '[data-tid="more-options-header"]';
  var ITEM_TID = 'theames-menu-item';

  function el(tag, props, children) {
    var e = document.createElement(tag);
    if (props) Object.keys(props).forEach(function (k) {
      if (k === 'style') e.style.cssText = props[k];
      else if (k === 'text') e.textContent = props[k];
      else if (k.slice(0, 2) === 'on') e.addEventListener(k.slice(2), props[k]);
      else e.setAttribute(k, props[k]);
    });
    (children || []).forEach(function (c) { e.appendChild(c); });
    return e;
  }

  var escHandler = null;
  function closePanel() {
    var p = document.getElementById(PANEL_ID);
    if (p) p.remove();
    if (escHandler) { document.removeEventListener('keydown', escHandler); escHandler = null; }
  }

  function openPanel() {
    // The browser extension shows its own panel (its popup page) instead of this one.
    if (typeof window.__theamesExternalPanel === 'function') { window.__theamesExternalPanel(); return; }
    closePanel();
    req('list')
      .then(function (data) { renderPanel(data); })
      .catch(function (e) { console.error('[theames] openPanel', e); });
  }
  window.__theamesOpenPanel = openPanel;
  window.__theamesClosePanel = closePanel;

  // Open the panel from the "..." item. The panel opens first; the flyout is
  // dismissed on the next tick (dismissing it synchronously here aborts the
  // rest of this handler).
  function activate() {
    openPanel();
    setTimeout(closeFlyout, 0);
  }

  // ---- the panel: one page, the same design as the browser extension's popup ----------------
  var PANEL_CSS = [
    '#theames-panel{position:fixed;inset:0;z-index:2147483647;display:flex;align-items:center;justify-content:center;background:rgba(0,0,0,.45);backdrop-filter:blur(2px)}',
    '#theames-panel .tp-card{width:420px;max-width:94vw;max-height:86vh;display:flex;flex-direction:column;background:#1f1f23;color:#ececf1;border-radius:14px;box-shadow:0 16px 50px rgba(0,0,0,.6);font:13px/1.45 -apple-system,"Segoe UI",system-ui,sans-serif;overflow:hidden}',
    '#theames-panel .tp-head{display:flex;align-items:center;gap:8px;padding:12px 14px;border-bottom:1px solid #34343c}',
    '#theames-panel .tp-title{flex:1;font-size:14px}#theames-panel .tp-title b{font-weight:700}',
    '#theames-panel .tp-body{overflow:auto;padding:10px 12px 14px}',
    '#theames-panel .tp-box{background:#29292e;border-radius:10px;padding:10px 12px;margin-bottom:10px}',
    '#theames-panel .tp-box h3{margin:0 0 6px;font-size:13px;font-weight:600}',
    '#theames-panel .tp-th{display:flex;align-items:baseline;gap:6px}#theames-panel .tp-th b{font-size:13px}',
    '#theames-panel label.tp-part{display:flex;align-items:center;gap:8px;padding:3px 0;cursor:pointer;margin:0}',
    '#theames-panel .tp-part input{margin:0}',
    '#theames-panel .tp-kind{font-size:11px;color:#9a9aa6;min-width:66px}',
    '#theames-panel .tp-vars{margin:6px 0 2px;padding-top:6px;border-top:1px solid #34343c}',
    '#theames-panel .tp-var{display:flex;align-items:center;gap:8px;padding:3px 0}#theames-panel .tp-var span{flex:1;font-size:12px}',
    '#theames-panel .tp-var input[type=range]{width:120px}',
    '#theames-panel .tp-var input[type=color]{width:34px;height:22px;padding:0;border:1px solid #34343c;border-radius:4px;background:none}',
    '#theames-panel .tp-foot{display:flex;align-items:center;gap:8px;margin-top:6px;padding-top:6px;border-top:1px solid #34343c;font-size:12px;color:#9a9aa6}',
    '#theames-panel .tp-grow{flex:1}',
    '#theames-panel button{font:inherit;padding:5px 10px;border-radius:6px;border:1px solid #34343c;background:#1f1f23;color:#ececf1;cursor:pointer}',
    '#theames-panel button:hover{border-color:#7f85f5}#theames-panel button:disabled{opacity:.5;cursor:default}',
    '#theames-panel button.tp-primary{background:#7f85f5;border-color:#7f85f5;color:#fff}',
    '#theames-panel button.tp-danger{color:#ff8a80}',
    '#theames-panel button.tp-link{border:0;background:none;padding:0;color:#9a9aa6;text-decoration:underline}',
    '#theames-panel button.tp-x{border:0;background:none;color:#9a9aa6;font-size:14px;padding:4px 6px}',
    '#theames-panel .tp-row{display:flex;gap:8px;align-items:center;flex-wrap:wrap;margin-top:6px}',
    '#theames-panel .tp-check{display:flex;gap:8px;align-items:center;cursor:pointer;margin:0}',
    '#theames-panel .tp-small{font-size:12px}#theames-panel .tp-muted{color:#9a9aa6}#theames-panel .tp-bad{color:#ff8a80}',
    '#theames-panel .tp-untrusted{margin:4px 0 6px;padding:6px 8px;border-radius:6px;background:rgba(255,138,128,.14);font-size:12px}',
    '#theames-panel .tp-upd{display:flex;align-items:center;gap:8px;padding:3px 0}',
    '#theames-panel .tp-empty{color:#9a9aa6;padding:16px 0;text-align:center}'
  ].join('');

  function toHex(v) {
    v = String(v || '').trim();
    if (/^#[0-9a-f]{3}$/i.test(v)) return '#' + v[1] + v[1] + v[2] + v[2] + v[3] + v[3];
    return /^#[0-9a-f]{6}$/i.test(v) ? v.toLowerCase() : '#000000';
  }
  function cls(c, props) { props = props || {}; props['class'] = c; return props; }
  // A button that needs a second click within 4 s.
  function twoStep(label, again, run, c) {
    var armed = null;
    var b = el('button', cls(c || '', { text: label, onclick: function () {
      if (!armed) { b.textContent = again; armed = setTimeout(function () { armed = null; b.textContent = label; }, 4000); return; }
      clearTimeout(armed); b.disabled = true; run();
    } }));
    return b;
  }

  function variableRow(t, v, disabled) {
    var isRange = v.type === 'range', isToggle = v.type === 'toggle', timer = null;
    function isOn(x) { return !/^(|0|false|off|no)$/i.test(String(x == null ? '' : x).trim()); }
    var input = el('input', isToggle ? { type: 'checkbox' } : isRange
      ? { type: 'range', min: String(v.min != null ? v.min : 0), max: String(v.max != null ? v.max : 10), step: String(v.step != null ? v.step : 1) }
      : { type: 'color' });
    if (isToggle) input.checked = isOn(v.value); else input.value = isRange ? String(v.value) : toHex(v.value);
    input.disabled = !!disabled;
    function same(a, b) { return isToggle ? isOn(a) === isOn(b) : isRange ? String(a) === String(b) : toHex(a) === toHex(b); }
    var reset = el('button', cls('tp-link', { text: 'reset', title: "Back to the theme's default" }));
    reset.style.display = same(v.value, v.default) ? 'none' : '';
    function cur() { return isToggle ? (input.checked ? '1' : '0') : input.value; }
    function send(value) {
      req('setVariable', { file: t.file, name: v.name, value: value });
      reset.style.display = value === null || same(value, v.default) ? 'none' : '';
    }
    input.addEventListener(isToggle ? 'change' : 'input', function () {
      clearTimeout(timer);
      timer = setTimeout(function () { send(cur()); }, 120);
    });
    reset.addEventListener('click', function () {
      if (isToggle) input.checked = isOn(v.default); else input.value = isRange ? String(v.default) : toHex(v.default);
      send(null);
    });
    return el('div', cls('tp-var'), [el('span', { text: v.label || v.name }), input, reset]);
  }

  function renderPanel(data) {
    var sel = data.selection || { mods: [], background: null, chats: null, icon: null };
    var modSel = sel.mods || [];

    // Every choice applies at once. One save at a time, always with what's ticked now: saves sent
    // together could be stored out of order, and an older one would undo the newest click.
    var saving = false, again = false;
    function save() {
      if (saving) { again = true; return; }
      saving = true;
      var q = function (s) { return document.querySelector('#' + PANEL_ID + ' ' + s); };
      var pick = function (s, attr) { var e = q(s); return e ? e.getAttribute(attr) || null : null; };
      req('setSelection', {
        mods: [].slice.call(document.querySelectorAll('#' + PANEL_ID + ' input[data-mod]:checked')).map(function (c) { return c.getAttribute('data-mod'); }),
        background: pick('input[data-bg]:checked', 'data-bg'),
        chats: pick('input[data-chat]:checked', 'data-chat'),
        icon: pick('input[data-icon]:checked', 'data-icon')
      }).catch(function (e) { console.error('[theames] setSelection', e); })
        .then(function () { saving = false; if (again) { again = false; save(); } });
    }
    function part(type, group, attr, ref, checked, kind, name, disabled) {
      var props = { type: type };
      props[attr] = ref;
      if (type === 'radio') props.name = 'theames-' + group;
      var input = el('input', props);
      input.checked = !!checked;
      input.disabled = !!disabled;
      input.addEventListener('change', save);
      return el('label', cls('tp-part'), [input, el('span', cls('tp-kind', { text: kind })), el('span', { text: name })]);
    }

    var boxes = [];
    // updates waiting (filled in below)
    var upd = el('div', cls('tp-box'));
    upd.style.display = 'none';
    boxes.push(upd);

    // Teams' own look, as the empty choice in each group
    boxes.push(el('div', cls('tp-box'), [
      part('radio', 'bg', 'data-bg', '', !sel.background, 'background', 'Teams default'),
      part('radio', 'chat', 'data-chat', '', !sel.chats, 'chats', 'Teams default'),
      part('radio', 'icon', 'data-icon', '', !sel.icon, 'icon', 'Teams default'),
      data.theamesIcon ? part('radio', 'icon', 'data-icon', '@theames', sel.icon === '@theames', 'icon', 'Theames') : null
    ].filter(Boolean)));

    (data.themes || []).forEach(function (t) {
      // A file Theames hasn't verified (added by hand, or changed since it was trusted) is never
      // applied: its parts can't be picked until the user trusts it in Theames' own native dialog.
      var off = t.trust && t.trust !== 'trusted';
      var kids = [el('div', cls('tp-th'), [el('b', { text: t.name }), el('span', cls('tp-muted tp-small tp-grow', { text: t.version || '' }))])];
      if (off) {
        var trustBtn = el('button', cls('tp-link', { text: 'Trust…', 'data-tid': 'theames-trust-theme', 'data-file': t.file, onclick: function () {
          trustBtn.disabled = true; trustBtn.textContent = 'Answer the Theames dialog…';
          req('trustTheme', { file: t.file }).then(openPanel, openPanel);
        } }));
        kids.push(el('div', cls('tp-untrusted', { 'data-tid': 'theames-untrusted' }), [
          el('span', { text: t.trust === 'changed' ? 'Changed since you trusted it, so it’s off. ' : 'Added outside Theames’ updates, so it’s off. ' }), trustBtn]));
      }
      (t.mods || []).forEach(function (m) { kids.push(part('checkbox', 'mod', 'data-mod', t.file + '::' + m, modSel.indexOf(t.file + '::' + m) >= 0, 'mod', m, off)); });
      (t.backgrounds || []).forEach(function (b) { kids.push(part('radio', 'bg', 'data-bg', t.file + '::' + b, sel.background === t.file + '::' + b, 'background', b, off)); });
      (t.chats || []).forEach(function (c) { kids.push(part('radio', 'chat', 'data-chat', t.file + '::' + c, sel.chats === t.file + '::' + c, 'chats', c, off)); });
      if (t.hasIcon) kids.push(part('radio', 'icon', 'data-icon', t.file, sel.icon === t.file, 'icon', t.name, off));
      if ((t.variables || []).length) kids.push(el('div', cls('tp-vars'), t.variables.map(function (v) { return variableRow(t, v, off); })));
      // this theme's own "check for updates" switch (off = never offered an update)
      var au = el('input', { type: 'checkbox', 'data-tid': 'theames-theme-auto', 'data-file': t.file });
      au.checked = t.autoUpdate !== false;
      au.addEventListener('change', function () { req('setThemeAutoUpdate', { file: t.file, on: au.checked }); });
      kids.push(el('div', cls('tp-foot'), [
        el('label', cls('tp-check tp-grow'), [au, el('span', { text: 'Check for updates' })]),
        twoStep('Remove', 'Remove?', function () { req('removeTheme', { file: t.file }).then(openPanel, openPanel); }, 'tp-link')
      ]));
      boxes.push(el('div', cls('tp-box', { 'data-file': t.file }), kids));
    });
    if (!(data.themes || []).length) {
      boxes.push(el('div', cls('tp-empty'), [el('span', { text: 'No themes yet. ' }),
        el('button', cls('tp-link', { text: 'Open the themes folder', onclick: function () { req('openFolder'); } }))]));
    }

    // settings, on the same page
    var auto = el('input', { type: 'checkbox', 'data-tid': 'theames-auto-check' });
    var status = el('span', cls('tp-small tp-muted tp-grow', { 'data-tid': 'theames-update-status' }));
    var check = el('button', { text: 'Check now', 'data-tid': 'theames-check-updates' });
    boxes.push(el('div', cls('tp-box'), [
      el('label', cls('tp-check'), [auto, el('span', { text: 'Check for updates automatically' })]),
      el('div', cls('tp-row'), [status, check]),
      el('div', cls('tp-row'), [
        el('button', { text: 'Open themes folder', onclick: function () { req('openFolder'); } }),
        el('span', cls('tp-grow')),
        twoStep('Uninstall Theames', 'Click again to uninstall', function () { req('uninstall').catch(function () {}); }, 'tp-danger')
      ])
    ]));

    var wasBusy = false, pollTimer = null;
    function renderUpdates(u) {
      var busy = !!(u.checking || u.installing);
      auto.checked = !!u.auto;
      var when = u.lastCheck && !busy ? ' · ' + new Date(u.lastCheck * 1000).toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' }) : '';
      status.textContent = (u.message || '') + when;
      status.className = 'tp-small tp-grow ' + (u.error ? 'tp-bad' : 'tp-muted');
      check.disabled = busy;
      check.textContent = u.checking ? 'Checking…' : 'Check now';
      var offers = u.available || [];
      while (upd.firstChild) upd.removeChild(upd.firstChild);
      upd.style.display = offers.length || u.installing ? '' : 'none';
      upd.appendChild(el('h3', { text: u.installing ? 'Installing…' : 'Updates' }));
      var list = el('div', { 'data-tid': 'theames-update-offers' });
      offers.forEach(function (o) {
        var label = o.name + (o.from ? ' ' + o.from + ' → ' + o.to : ' ' + o.to) + (o.id === 'app' ? ' · restarts Theames' : '');
        var b = el('button', cls('tp-primary', { text: 'Update', 'data-tid': 'theames-install-update', 'data-id': o.id,
          onclick: function () { req('installUpdates', { which: o.id }).then(renderUpdates).then(poll); } }));
        b.disabled = busy;
        list.appendChild(el('div', cls('tp-upd'), [el('span', cls('tp-grow', { text: label })), b]));
      });
      upd.appendChild(list);
      if (offers.length > 1) {
        var all = el('button', { text: 'Update all', 'data-tid': 'theames-install-all', onclick: function () { req('installUpdates', { which: 'all' }).then(renderUpdates).then(poll); } });
        all.disabled = busy;
        upd.appendChild(el('div', cls('tp-row'), [all]));
      }
      // an install that just finished: reopen so the panel shows the new versions
      if (wasBusy && !busy && /^Updated/.test(u.message || '')) setTimeout(openPanel, 600);
      wasBusy = busy;
      return u;
    }
    function poll(u) {
      if (!u || !(u.checking || u.installing) || pollTimer) return;
      pollTimer = setTimeout(function () {
        pollTimer = null;
        if (!document.getElementById(PANEL_ID)) return;
        req('getUpdates').then(renderUpdates).then(poll).catch(function () {});
      }, 1000);
    }
    auto.addEventListener('change', function () { req('setAutoCheck', { on: auto.checked }).then(renderUpdates).then(poll); });
    check.addEventListener('click', function () { req('checkUpdates').then(renderUpdates).then(poll); });
    // never hidden: if Theames can't be reached, Check now still shows, with why
    req('getUpdates').then(renderUpdates).then(poll).catch(function (e) {
      renderUpdates({ version: data.version || '?', auto: true, message: "Couldn't get the update status from Theames" + (e && e.message ? ' (' + e.message + ')' : ''), error: true, available: [] });
    });

    var card = el('div', cls('tp-card'), [
      el('div', cls('tp-head'), [
        el('span', { text: '🎨' }),
        el('div', cls('tp-title'), [el('b', { text: 'Theames' }), el('span', cls('tp-muted', { text: data.version ? ' v' + data.version : '', 'data-tid': 'theames-version' }))]),
        el('button', cls('tp-x', { text: '✕', 'aria-label': 'Close', onclick: closePanel }))
      ]),
      el('div', cls('tp-body'), boxes)
    ]);
    var style = el('style', { text: PANEL_CSS });
    var overlay = el('div', { id: PANEL_ID, onclick: function (e) { if (e.target === overlay) closePanel(); } }, [style, card]);
    overlay.tabIndex = -1;
    escHandler = function (ev) { if (ev.key === 'Escape') closePanel(); };
    document.addEventListener('keydown', escHandler);
    document.body.appendChild(overlay);
  }

  function btnStyle(bg) {
    return 'background:' + bg + ';color:#fff;border:0;border-radius:8px;padding:7px 12px;cursor:pointer;font:13px sans-serif';
  }

  // Dismiss the open "..." flyout via an outside pointer interaction (how
  // Fluent closes its menu). No Escape — that would also close our modal.
  // Dispatching these synthetically can abort the current call frame, so this
  // is always run on its own tick, after the panel is already opening.
  function closeFlyout() {
    try {
      ['pointerdown', 'mousedown', 'mouseup', 'click'].forEach(function (type) {
        document.body.dispatchEvent(new MouseEvent(type, { bubbles: true, cancelable: true, view: window }));
      });
    } catch (e) {}
  }

  // Add a native-looking "Theames" item to the Settings-and-more flyout,
  // reusing the current items' Fluent classes so it matches whatever Teams
  // build is running.
  function injectMenuItem(menu) {
    if (!menu || menu.querySelector('[data-tid="' + ITEM_TID + '"]')) return;
    var sample = menu.querySelector('[role="menuitem"]');
    if (!sample) return;

    var item = document.createElement('div');
    item.setAttribute('role', 'menuitem');
    item.setAttribute('tabindex', '0');
    item.setAttribute('data-tid', ITEM_TID);
    item.className = sample.className;

    var si = sample.querySelector('.fui-MenuItem__icon');
    var sc = sample.querySelector('.fui-MenuItem__content');
    var icon = el('span', { style: 'display:inline-flex;align-items:center;justify-content:center' });
    icon.className = si ? si.className : '';
    icon.textContent = '🎨';
    var label = el('span', { text: 'Theames' });
    label.className = sc ? sc.className : '';
    item.appendChild(icon);
    item.appendChild(label);

    menu.appendChild(item);
  }

  // Inject our item and keep it present: Teams/React re-renders the menu and
  // drops nodes it doesn't own, so re-add ours whenever it disappears while the
  // menu is open.
  function injectAndWatch(menu) {
    injectMenuItem(menu);
    if (menu.__theamesObserved) return;
    menu.__theamesObserved = true;
    var obs = new MutationObserver(function () {
      if (!document.contains(menu)) { obs.disconnect(); return; }
      if (!menu.querySelector('[data-tid="' + ITEM_TID + '"]')) injectMenuItem(menu);
    });
    obs.observe(menu, { childList: true, subtree: true });
    menuWatchers.push([menu, obs]);
  }

  // When the "..." trigger is clicked, poll briefly for the flyout and inject.
  // Activation of our item is intercepted at the window-capture level, before
  // Teams' own handlers can swallow the event.
  function hookFlyout() {
    if (window.__theamesFlyoutHooked) return;
    window.__theamesFlyoutHooked = true;

    on(document, 'click', function (e) {
      var trigger = e.target.closest && e.target.closest(TRIGGER_SELECTOR);
      if (!trigger) return;
      var tries = 0;
      var iv = setInterval(function () {
        var menu = document.querySelector(MENU_SELECTOR);
        if (menu) { injectAndWatch(menu); clearInterval(iv); }
        if (++tries > 25) clearInterval(iv);
      }, 30);
    }, true);

    var activateHandler = function (e) {
      var hit = e.target && e.target.closest && e.target.closest('[data-tid="' + ITEM_TID + '"]');
      if (!hit) return;
      if (e.type === 'keydown' && e.key !== 'Enter' && e.key !== ' ') return;
      e.preventDefault();
      e.stopImmediatePropagation();
      activate();
    };
    on(window, 'click', activateHandler, true);
    on(window, 'keydown', activateHandler, true);
  }

  // ---- "Updates available" prompt ------------------------------------------
  // Theames only checks in the background; this asks the user. "Later" hides it until a check
  // offers something different (remembered across windows and restarts).
  var PROMPT_ID = 'theames-update-prompt';
  var PROMPT_SEEN = 'theames.updates.dismissed';
  function offersKey(offers) { return offers.map(function (o) { return o.id + '@' + o.to; }).sort().join('|'); }
  function showUpdatePrompt(u) {
    var offers = (u && u.available) || [];
    var old = document.getElementById(PROMPT_ID);
    if (!offers.length || u.installing || document.getElementById(PANEL_ID)) { if (old) old.remove(); return; }
    // only in a real window: Teams keeps hidden 1x1 host pages around too
    if (window.innerWidth < 400 || window.innerHeight < 300) return;
    var key = offersKey(offers);
    try { if (localStorage.getItem(PROMPT_SEEN) === key) { if (old) old.remove(); return; } } catch (e) {}
    if (old && old.getAttribute('data-key') === key) return;
    if (old) old.remove();
    var names = offers.map(function (o) { return o.name + ' ' + o.to; }).join(', ');
    var box = el('div', { id: PROMPT_ID, 'data-key': key, role: 'alertdialog', 'aria-label': 'Theames updates available',
      style: 'position:fixed;right:20px;bottom:20px;z-index:2147483646;max-width:340px;background:#1f1f1f;color:#fff;' +
        'border:1px solid #3a3a3a;border-radius:12px;padding:12px 14px;font:13px -apple-system,Segoe UI,sans-serif;box-shadow:0 10px 36px rgba(0,0,0,.55)' }, [
      el('div', { text: 'Theames updates available', style: 'font-weight:600;margin-bottom:4px' }),
      el('div', { text: names, style: 'font-size:12px;opacity:.8;margin-bottom:10px' }),
      el('div', { style: 'display:flex;gap:8px;justify-content:flex-end' }, [
        el('button', { text: 'Later', 'data-tid': 'theames-update-later', style: btnStyle('#444') + ';padding:5px 12px',
          onclick: function () { try { localStorage.setItem(PROMPT_SEEN, key); } catch (e) {} box.remove(); } }),
        el('button', { text: 'Review', 'data-tid': 'theames-update-review', style: btnStyle('#5b5fc7') + ';padding:5px 12px',
          onclick: function () { box.remove(); openPanel(); } })
      ])
    ]);
    document.body.appendChild(box);
  }
  var promptTimer = null;
  function pollUpdatePrompt() {
    req('getUpdates').then(showUpdatePrompt).catch(function () {});
    promptTimer = setTimeout(pollUpdatePrompt, 5 * 60 * 1000);
  }
  window.__theamesCheckUpdatePrompt = function () { return req('getUpdates').then(showUpdatePrompt); };

  function boot() {
    if (!document.body) { setTimeout(boot, 300); return; }
    hookFlyout();
    window.__theamesApplyTheme();
    setTimeout(pollUpdatePrompt, 45 * 1000); // after Theames' first background check (30s after start)
  }

  boot();
})();
