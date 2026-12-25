// Tracks started <video>/<audio> so the chrome can offer a download once
// playback begins. The UI polls window.__rbMediaPlayback().
(() => {
  if (window.__rbMediaPlaybackInstalled) {
    return;
  }
  window.__rbMediaPlaybackInstalled = true;

  const started = [];
  const blobs = {};
  const mseByUrl = {};
  const mseBuffers = typeof WeakMap === 'function' ? new WeakMap() : null;
  const mark = (el) => {
    if (el && started.indexOf(el) < 0) {
      started.push(el);
    }
  };

  const rememberBlob = (url, blob) => {
    try {
      if (url && blob && typeof Blob !== 'undefined' && blob instanceof Blob && blob.size) {
        blobs[url] = blob;
      }
    } catch (_) {}
  };

  const mseState = (ms) => {
    if (!mseBuffers || !ms) return null;
    let state = mseBuffers.get(ms);
    if (!state) {
      state = { tracks: [] };
      mseBuffers.set(ms, state);
    }
    return state;
  };

  const copyChunk = (data) => {
    if (!data) return null;
    if (data instanceof ArrayBuffer) {
      return new Uint8Array(data.slice(0));
    }
    if (ArrayBuffer.isView(data)) {
      return new Uint8Array(data.buffer.slice(data.byteOffset, data.byteOffset + data.byteLength));
    }
    return null;
  };

  try {
    if (typeof MediaSource !== 'undefined' && MediaSource.prototype) {
      const origAdd = MediaSource.prototype.addSourceBuffer;
      MediaSource.prototype.addSourceBuffer = function (mime) {
        const sb = origAdd.call(this, mime);
        const state = mseState(this);
        const track = { mime: mime || '', chunks: [] };
        if (state) state.tracks.push(track);
        const origAppend = sb.appendBuffer;
        sb.appendBuffer = function (data) {
          try {
            const copy = copyChunk(data);
            if (copy && copy.length) track.chunks.push(copy);
          } catch (_) {}
          return origAppend.call(this, data);
        };
        return sb;
      };
    }
  } catch (_) {}

  const assembleMse = (ms) => {
    try {
      const state = mseBuffers && mseBuffers.get(ms);
      if (!state || !state.tracks.length) return null;
      const video = state.tracks.find((track) => String(track.mime || '').indexOf('video/') === 0);
      const track = video || state.tracks[0];
      if (!track || !track.chunks.length) return null;
      const blob = new Blob(track.chunks, { type: track.mime || 'video/mp4' });
      return blob.size ? blob : null;
    } catch (_) {
      return null;
    }
  };

  try {
    const origCreate = URL.createObjectURL.bind(URL);
    URL.createObjectURL = function (obj) {
      const url = origCreate(obj);
      rememberBlob(url, obj);
      try {
        if (url && typeof MediaSource !== 'undefined' && obj instanceof MediaSource) {
          mseByUrl[url] = obj;
        }
      } catch (_) {}
      return url;
    };
  } catch (_) {}

  try {
    const origFetch = window.fetch.bind(window);
    window.fetch = function () {
      const args = arguments;
      return origFetch.apply(window, args).then((response) => {
        try {
          const req = args[0];
          const url = abs(typeof req === 'string' ? req : req && req.url);
          const mime = (response.headers && response.headers.get('content-type')) || '';
          if (url && (mediaUrl(url) || mime.indexOf('video/') === 0 || mime.indexOf('audio/') === 0)) {
            response
              .clone()
              .blob()
              .then((blob) => rememberBlob(url, blob))
              .catch(() => {});
          }
        } catch (_) {}
        return response;
      });
    };
  } catch (_) {}

  try {
    const origOpen = XMLHttpRequest.prototype.open;
    const origSend = XMLHttpRequest.prototype.send;
    XMLHttpRequest.prototype.open = function (method, url) {
      this.__rbMediaUrl = abs(url);
      return origOpen.apply(this, arguments);
    };
    XMLHttpRequest.prototype.send = function () {
      this.addEventListener('load', function () {
        try {
          const url = this.__rbMediaUrl;
          const mime = this.getResponseHeader('content-type') || '';
          if (!url || !(mediaUrl(url) || mime.indexOf('video/') === 0 || mime.indexOf('audio/') === 0)) {
            return;
          }
          if (this.response instanceof Blob) {
            rememberBlob(url, this.response);
          } else if (this.response instanceof ArrayBuffer) {
            rememberBlob(url, new Blob([this.response], { type: mime }));
          }
        } catch (_) {}
      });
      return origSend.apply(this, arguments);
    };
  } catch (_) {}

  document.addEventListener(
    'play',
    (event) => {
      const el = event.target;
      if (el && (el.tagName === 'VIDEO' || el.tagName === 'AUDIO')) {
        mark(el);
      }
    },
    true,
  );

  const abs = (value) => {
    try {
      return new URL(value, location.href).href;
    } catch (_) {
      return '';
    }
  };

  const collectSources = (el) => {
    const sources = [];
    const seen = {};
    const add = (raw, mime, height) => {
      const url = abs(raw);
      if (!url || seen[url]) return;
      seen[url] = true;
      sources.push({
        url,
        mime: mime || '',
        height: height || null,
      });
    };
    add(el.currentSrc || el.src, el.getAttribute('type') || '', el.videoHeight || null);
    el.querySelectorAll('source').forEach((source) => {
      add(source.src, source.type || '', null);
    });
    return sources;
  };

  const mediaUrl = (value) => {
    const lower = String(value || '').toLowerCase();
    return (
      lower.indexOf('.mp4') >= 0 ||
      lower.indexOf('.webm') >= 0 ||
      lower.indexOf('.m4a') >= 0 ||
      lower.indexOf('.mp3') >= 0 ||
      lower.indexOf('.m3u8') >= 0 ||
      lower.indexOf('mime=video') >= 0 ||
      lower.indexOf('mime=audio') >= 0 ||
      lower.indexOf('googlevideo.com') >= 0
    );
  };

  const collectNetworkSources = () => {
    const sources = [];
    const seen = {};
    try {
      performance.getEntriesByType('resource').forEach((entry) => {
        const url = abs(entry.name);
        if (!url || seen[url] || url.indexOf('blob:') === 0) return;
        const kind = entry.initiatorType || '';
        if (kind === 'video' || kind === 'audio' || kind === 'media' || mediaUrl(url)) {
          seen[url] = true;
          sources.push({ url, mime: '', height: null });
        }
      });
    } catch (_) {}
    return sources;
  };

  window.__rbMediaPlayback = () => {
    const items = [];
    document.querySelectorAll('video, audio').forEach((el) => {
      const playing = !el.paused && !el.ended;
      const hasStarted = started.indexOf(el) >= 0 || playing || el.currentTime > 0;
      if (!hasStarted) return;
      const sources = collectSources(el);
      collectNetworkSources().forEach((source) => {
        if (!sources.some((existing) => existing.url === source.url)) {
          sources.push(source);
        }
      });
      items.push({
        kind: el.tagName === 'AUDIO' ? 'audio' : 'video',
        playing,
        width: el.videoWidth || null,
        height: el.videoHeight || null,
        duration: isFinite(el.duration) ? el.duration : null,
        sources,
      });
    });
    const youtube = window.__rbYouTubeMedia || null;
    return {
      pageUrl: location.href,
      title: document.title || '',
      active: items.length > 0 || !!(youtube && youtube.started),
      items,
      youtube,
    };
  };

  const bytesToBase64 = (bytes) => {
    let binary = '';
    const chunk = 0x8000;
    for (let i = 0; i < bytes.length; i += chunk) {
      binary += String.fromCharCode.apply(null, bytes.subarray(i, i + chunk));
    }
    return btoa(binary);
  };

  window.__rbMediaExportStart = (url) => {
    window.__rbMediaExport = {
      status: 'pending',
      mime: '',
      error: null,
      bytes: null,
      offset: 0,
    };
    (async () => {
      try {
        let blob = blobs[url] || null;
        if (!blob && mseByUrl[url]) {
          blob = assembleMse(mseByUrl[url]);
        }
        if (!blob) {
          const response = await fetch(url);
          blob = await response.blob();
        }
        if (!blob || !blob.size) {
          throw new Error('empty media blob');
        }
        if (blob.size > 512 * 1024 * 1024) {
          throw new Error('media is too large to export from the page');
        }
        const buffer = await blob.arrayBuffer();
        window.__rbMediaExport.bytes = new Uint8Array(buffer);
        window.__rbMediaExport.mime = blob.type || '';
        window.__rbMediaExport.status = 'ready';
      } catch (err) {
        window.__rbMediaExport.status = 'error';
        window.__rbMediaExport.error = String(err && err.message ? err.message : err);
      }
    })();
    return true;
  };

  window.__rbMediaExportPoll = () => {
    const state = window.__rbMediaExport;
    if (!state) return { status: 'idle' };
    if (state.status !== 'ready') {
      return { status: state.status, error: state.error, mime: state.mime };
    }
    const size = 192 * 1024;
    const start = state.offset;
    const end = Math.min(state.bytes.length, start + size);
    const chunk = bytesToBase64(state.bytes.subarray(start, end));
    state.offset = end;
    const done = end >= state.bytes.length;
    const total = state.bytes.length;
    if (done) state.bytes = null;
    return {
      status: 'ready',
      mime: state.mime,
      chunk,
      done,
      total,
    };
  };
})();
