// Injected into every claude.ai account webview, before the page's own scripts.
// Turns web notifications into native desktop notifications (tagged with the account).
(() => {
  if (window.__rustyClaude) return;
  window.__rustyClaude = true;

  // CEF on Linux: clicking a child browser doesn't give it keyboard focus by itself.
  window.addEventListener('pointerdown', () => {
    window.__TAURI_INTERNALS__?.invoke('focus_self').catch(() => {});
  }, true);

  // Many claude.ai buttons (permission prompts, the OAuth org picker and Authorize, ...) have
  // an anti-clickjacking guard: they work only once the page has had focus for 700 ms, stop
  // on any window blur, and re-arm only on a window 'focus' event. CEF on Linux reports focus
  // unreliably for these embedded browsers: document.hasFocus() is false, and after one blur
  // (focus moving to the sidebar, say) no 'focus' event comes back, so the buttons stayed
  // dead. The page's focus is the app window's instead: the app reports changes through
  // __rcAppFocus, and blurs CEF sends while the window still has focus are dropped.
  {
    let appFocused = true; // until the app answers below
    const visible = () => document.visibilityState === 'visible';
    Document.prototype.hasFocus = function () {
      return appFocused && visible();
    };
    // Registered before the page's own listeners, so this runs first and stops them.
    window.addEventListener('blur', (e) => {
      if (e.isTrusted && e.target === window && appFocused) e.stopImmediatePropagation();
    }, true);
    // The guard resets when the page is hidden (another account shown) and re-arms on 'focus'.
    document.addEventListener('visibilitychange', () => {
      if (appFocused && visible()) window.dispatchEvent(new FocusEvent('focus'));
    });
    const setFocus = (f) => {
      if (f === appFocused) return;
      appFocused = f;
      window.dispatchEvent(new FocusEvent(f ? 'focus' : 'blur'));
    };
    Object.defineProperty(window, '__rcAppFocus', { value: setFocus });
    window.__TAURI_INTERNALS__?.invoke('window_focused').then((f) => setFocus(!!f), () => {});
  }

  // Moving a host session to this account opens Claude Code's sign-in here. The app approves
  // it itself (it checks the page and that a move it started is waiting on it); the page only
  // says where Authorize is, once it has been on screen long enough for claude.ai's focus
  // guard to accept a click. The window may not have focus meanwhile, so the page is told it
  // has: the click comes from the app, not from something on the page.
  if (location.pathname === '/oauth/authorize') {
    const invoke = window.__TAURI_INTERNALS__?.invoke;
    invoke?.('oauth_auto').then((ok) => {
      if (!ok) return;
      window.__rcAppFocus?.(true);
      const until = Date.now() + 60000;
      let seen = 0;
      const tick = () => {
        if (Date.now() > until) return;
        const b = [...document.querySelectorAll('button')].find((e) => e.textContent.trim() === 'Authorize');
        if (!b || b.disabled || b.getAttribute('aria-disabled') === 'true' || !b.getClientRects().length) {
          seen = 0;
          return setTimeout(tick, 300);
        }
        if (!seen) seen = Date.now();
        if (Date.now() - seen < 1500) return setTimeout(tick, 300);
        b.scrollIntoView({ block: 'center' });
        const r = b.getBoundingClientRect();
        const x = r.left + r.width / 2, y = r.top + r.height / 2;
        if (!b.contains(document.elementFromPoint(x, y))) return setTimeout(tick, 300); // covered
        invoke('oauth_authorize_click', { x, y }).catch(() => {});
      };
      tick();
    }, () => {});
  }

  // Usage limits and when they reset (5-hour session, weekly, per-model weekly), read from
  // claude.ai's own usage API with this tab's session and handed to the app, which keeps
  // them in usage.json for other tools. Nothing leaves the app from here.
  if (window.top === window && location.hostname === 'claude.ai') {
    const invoke = window.__TAURI_INTERNALS__?.invoke;
    const poll = async () => {
      try {
        const res = await fetch('/api/organizations', { credentials: 'include' });
        if (!res.ok) return;
        const orgs = await res.json();
        const out = [];
        for (const o of Array.isArray(orgs) ? orgs : []) {
          if (!o?.uuid) continue;
          const u = await fetch(`/api/organizations/${o.uuid}/usage`, { credentials: 'include' });
          if (u.ok) out.push({ uuid: o.uuid, name: o.name ?? '', usage: await u.json() });
        }
        if (out.length) await invoke?.('usage_report', { orgs: out });
      } catch {}
    };
    setTimeout(poll, 15000);
    setInterval(poll, 5 * 60 * 1000);
  }

  // Free usage resets Anthropic grants (a reset to redeem before an expiry date) appear in
  // the Usage panel of claude.ai's settings. The page's own API replies are passed to the
  // app (reset_seen), which lists them per account; nothing leaves the app. The panel is
  // loaded now and then in a hidden frame, so they're recorded without opening it.
  if (location.hostname === 'claude.ai') {
    const top = window.top === window;
    const report = top
      ? (url, body) => window.__TAURI_INTERNALS__?.invoke('reset_seen', { url, body }).catch(() => {})
      : (url, body) => { try { window.top.__rcResetSeen?.(url, body); } catch {} };
    if (top) Object.defineProperty(window, '__rcResetSeen', { value: report });
    // Billing replies mention resets and expiry too (cycle resets, card expiry): not these.
    const skip = /subscription|billing|payment|invoice/i;
    const looksLikeReset = (t) => /reset/i.test(t) && /expir|valid_?until|redeem/i.test(t);
    const origFetch = window.fetch;
    window.fetch = async function (...args) {
      const res = await origFetch.apply(this, args);
      try {
        const url = String(args[0]?.url ?? args[0]);
        if (url.includes('/api/') && !skip.test(url) && (res.headers.get('content-type') || '').includes('json')) {
          res.clone().text().then((t) => { if (t.length < 500000 && looksLikeReset(t)) report(url, t); }, () => {});
        }
      } catch {}
      return res;
    };
    if (top) {
      const peek = () => {
        if (document.querySelector('iframe[data-rc-usage]')) return;
        const f = document.createElement('iframe');
        f.dataset.rcUsage = '';
        f.src = '/settings/usage';
        f.setAttribute('aria-hidden', 'true');
        f.tabIndex = -1;
        f.style.cssText = 'position:fixed;width:1200px;height:900px;left:-10000px;top:0;border:0;visibility:hidden;pointer-events:none';
        document.documentElement.appendChild(f);
        setTimeout(() => f.remove(), 60000);
      };
      setTimeout(peek, 30000);
      setInterval(peek, 30 * 60 * 1000);
    }
  }

  // claude.ai ignores a mouse click on a question's option if the pointer moved 4px or more
  // between press and release (it takes that for a drag to select text). Clicking on an Apple
  // trackpad under Linux often moves the cursor that much, so the answers never registered.
  // Small moves on an option now count as a click: the release reports the press position.
  {
    let down = null;
    window.addEventListener('pointerdown', (e) => {
      down = e.pointerType === 'mouse' && e.target instanceof Element && e.target.closest('[data-cds-option]')
        ? { x: e.clientX, y: e.clientY } : null;
    }, true);
    window.addEventListener('pointerup', (e) => {
      if (!down || e.pointerType !== 'mouse') return;
      const { x, y } = down;
      down = null;
      if (Math.hypot(e.clientX - x, e.clientY - y) < 24) {
        Object.defineProperty(e, 'clientX', { value: x });
        Object.defineProperty(e, 'clientY', { value: y });
      }
    }, true);
  }

  // CEF on Linux is built without H.264, H.265 and AAC, so most MP4s won't play. When a
  // video or audio element can't play its source, the app converts the file to WebM with
  // ffmpeg (see media.rs) and the element plays that instead.
  (() => {
    const invoke = (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args);
    const CHUNK = 4 << 20;
    const results = new Map(); // source URL -> Promise of a blob: URL for the converted file
    const ours = new Set(); // blob: URLs of converted files
    let queue = Promise.resolve(); // one conversion at a time
    let pending = 0;

    const toB64 = (u8) => {
      if (u8.toBase64) return u8.toBase64();
      let s = '';
      for (let i = 0; i < u8.length; i += 0x8000) s += String.fromCharCode.apply(null, u8.subarray(i, i + 0x8000));
      return btoa(s);
    };
    const fromB64 = (s) => (Uint8Array.fromBase64 ? Uint8Array.fromBase64(s) : Uint8Array.from(atob(s), (c) => c.charCodeAt(0)));

    let toastEl, toastTimer;
    const hideToast = () => toastEl?.remove();
    const toast = (text, ms) => {
      if (!document.body) return;
      if (!toastEl) {
        toastEl = document.createElement('div');
        toastEl.setAttribute('role', 'status');
        toastEl.style.cssText =
          'position:fixed;left:50%;bottom:24px;transform:translateX(-50%);z-index:2147483647;' +
          'max-width:80vw;padding:8px 14px;border-radius:8px;background:rgba(20,20,20,.88);color:#fff;' +
          'font:13px/1.4 system-ui,sans-serif;pointer-events:none';
      }
      toastEl.textContent = text;
      if (!toastEl.isConnected) document.body.appendChild(toastEl);
      clearTimeout(toastTimer);
      if (ms) toastTimer = setTimeout(hideToast, ms);
    };

    async function convert(src) {
      toast('Converting video for playback…');
      const res = await fetch(src);
      if (!res.ok) throw new Error(`couldn't load it (${res.status})`);
      const bytes = new Uint8Array(await res.arrayBuffer());
      const id = crypto.randomUUID();
      try {
        for (let off = 0; off < bytes.length; off += CHUNK) {
          await invoke('media_upload', { id, offset: off, data: toB64(bytes.subarray(off, off + CHUNK)) });
        }
        await invoke('media_convert', { id });
        let st;
        while ((st = await invoke('media_status', { id })).state === 'running') {
          toast(`Converting video for playback… ${Math.round(st.progress * 100)}%`);
          await new Promise((r) => setTimeout(r, 400));
        }
        if (st.state === 'failed') throw new Error(st.error);
        const parts = [];
        for (let off = 0; off < st.size; off += CHUNK) {
          parts.push(fromB64(await invoke('media_read', { id, offset: off, len: CHUNK })));
        }
        return URL.createObjectURL(new Blob(parts, { type: 'video/webm' }));
      } finally {
        invoke('media_done', { id }).catch(() => {});
      }
    }

    function play(el, src) {
      if (!src || ours.has(src) || el.__rcConverting === src || !window.__TAURI_INTERNALS__) return;
      el.__rcConverting = src;
      let p = results.get(src);
      if (!p) {
        p = queue = queue.catch(() => {}).then(() => convert(src));
        results.set(src, p);
        pending++;
        const settle = () => { if (!--pending) hideToast(); };
        p.then(settle, settle);
      }
      p.then((url) => {
        ours.add(url);
        if (el.isConnected && el.__rcConverting === src) el.src = url;
      }, (e) => {
        console.warn('[RustyClaude] video conversion failed:', e);
        toast(`Couldn't convert this video: ${e?.message || e}`, 6000);
      });
    }

    window.addEventListener('error', (e) => {
      const t = e.target;
      if (t instanceof HTMLMediaElement) {
        const code = t.error?.code;
        if (code !== MediaError.MEDIA_ERR_SRC_NOT_SUPPORTED && code !== MediaError.MEDIA_ERR_DECODE) return;
        const src = t.currentSrc || t.src;
        if (ours.has(src)) {
          console.warn('[RustyClaude] converted video failed to play:', t.error?.message);
          toast("Couldn't play the converted video", 6000);
        } else {
          play(t, src);
        }
      } else if (t instanceof HTMLSourceElement && t.parentElement instanceof HTMLMediaElement) {
        // Fires for each <source> that fails; convert once the element has run out of them.
        const el = t.parentElement;
        setTimeout(() => {
          if (el.networkState === HTMLMediaElement.NETWORK_NO_SOURCE && !el.currentSrc) play(el, t.src);
        });
      }
    }, true);

    // An H.264 video whose audio the build can play (Opus, MP3) doesn't fail: it plays the
    // sound and shows nothing.
    window.addEventListener('loadedmetadata', (e) => {
      const t = e.target;
      if (t instanceof HTMLVideoElement && t.videoWidth === 0 && !ours.has(t.currentSrc)) play(t, t.currentSrc);
    }, true);
  })();

  const notify = (title, opts) => {
    try {
      window.__TAURI_INTERNALS__?.invoke('web_notify', {
        title: String(title ?? ''),
        body: String(opts?.body ?? ''),
      });
    } catch (_) {}
  };

  class NativeNotification extends EventTarget {
    constructor(title, opts = {}) {
      super();
      this.title = title;
      this.body = opts.body ?? '';
      this.tag = opts.tag ?? '';
      this.data = opts.data;
      this.onclick = this.onclose = this.onerror = this.onshow = null;
      notify(title, opts);
    }
    static get permission() { return 'granted'; }
    static requestPermission(cb) {
      if (typeof cb === 'function') cb('granted');
      return Promise.resolve('granted');
    }
    close() {}
  }
  try {
    Object.defineProperty(window, 'Notification', { value: NativeNotification, writable: true, configurable: true });
  } catch (_) {}

  if (window.ServiceWorkerRegistration) {
    ServiceWorkerRegistration.prototype.showNotification = function (title, opts) {
      notify(title, opts);
      return Promise.resolve();
    };
  }

  const query = navigator.permissions?.query?.bind(navigator.permissions);
  if (query) {
    navigator.permissions.query = (desc) =>
      desc?.name === 'notifications'
        ? Promise.resolve({ state: 'granted', status: 'granted', onchange: null, addEventListener() {}, removeEventListener() {} })
        : query(desc);
  }
})();
