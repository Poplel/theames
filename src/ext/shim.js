// Theames page shim (MAIN world, before bootstrap.js): connects bootstrap.js to the Theames
// extension's service worker, which holds the encrypted channel to Theames. Teams builds its
// visible windows from a hidden host page; those windows get no extension bindings of their own,
// so this borrows the host's (window.opener) chrome.runtime.
(function () {
  if (window.__theamesShim) return;
  window.__theamesShim = true;
  var EXT_ID = "__EXT_ID__";

  function runtime() {
    for (var w = window, hops = 0; w && hops < 4; hops++) {
      try { if (w.chrome && w.chrome.runtime && typeof w.chrome.runtime.sendMessage === "function") return w.chrome.runtime; } catch (e) {}
      try { w = w.opener; } catch (e) { w = null; }
    }
    return null;
  }
  function ask(msg) {
    return new Promise(function (resolve) {
      var rt = runtime();
      if (!rt) return resolve({ ok: false, error: "the Theames extension isn't reachable from this window" });
      try {
        rt.sendMessage(EXT_ID, msg, function (res) {
          var err = rt.lastError;
          resolve(res || { ok: false, error: err ? err.message : "no reply from the Theames extension" });
        });
      } catch (e) { resolve({ ok: false, error: String(e.message || e) }); }
    });
  }

  // bootstrap.js -> Theames
  window.__theamesSend = function (raw) {
    var req = JSON.parse(raw);
    ask({ kind: "req", action: req.action, payload: req.payload }).then(function (res) {
      if (typeof window.__theamesOnResponse === "function")
        window.__theamesOnResponse(JSON.stringify({ id: req.id, ok: !!res.ok, data: res.data, error: res.error }));
      // the change applies here at once; every other window picks it up from the next event poll
      if (res.apply && typeof window.__theamesApplyTheme === "function") { lastVersion = null; window.__theamesApplyTheme(); }
    });
  };
  // bootstrap.js asks for mod files to be injected (by the browser, into every Teams window)
  window.__theamesLoadMods = function (files) { return ask({ kind: "loadMods", files: files }); };

  // Theames -> pages: a version number that goes up whenever the theme changed, and uninstall.
  var lastVersion = null, readySent = false;
  function poll() {
    ask({ kind: "events" }).then(function (res) {
      var ev = res && res.ok && res.data;
      if (ev) {
        if (ev.uninstall) {
          try { window.__theamesCleanup && window.__theamesCleanup(); } catch (e) {}
          ["theames-background", "theames-chats", "theames-transparency", "theames-update-prompt"].forEach(function (id) { var s = document.getElementById(id); if (s) s.remove(); });
          ["__theamesOpenPanel", "__theamesClosePanel", "__theamesApplyTheme", "__theamesCleanup", "__theamesBootstrapped", "__theamesSend",
           "__theamesOnResponse", "__theamesReq", "__theamesRunMod", "__theamesLoadMods", "__theamesCheckUpdatePrompt"].forEach(function (k) { try { delete window[k]; } catch (e) {} });
          return; // stop polling
        }
        if (lastVersion !== null && ev.version !== lastVersion && typeof window.__theamesApplyTheme === "function") window.__theamesApplyTheme();
        lastVersion = ev.version;
      }
      if (!readySent && document.querySelector('[data-tid="more-options-header"]')) {
        readySent = true;
        ask({ kind: "req", action: "__ready" });
      }
      setTimeout(poll, 3000);
    });
  }
  setTimeout(poll, 1500);
})();
