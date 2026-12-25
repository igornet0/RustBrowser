// YouTube playback fallback for engines without Media Source Extensions.
// Servo 0.5 has no MediaSource, and the modern YouTube player requires it
// (or SABR). Play a muxed progressive stream when one exists; otherwise play
// the iOS/Android adaptive video and audio URLs together in native elements.
(() => {
  const host = location.hostname.replace(/^www\./, '');
  if (
    host !== 'youtube.com' &&
    host !== 'm.youtube.com' &&
    host !== 'youtube-nocookie.com' &&
    host !== 'music.youtube.com'
  ) {
    return;
  }
  if (window.MediaSource || window.ManagedMediaSource) {
    return;
  }
  if (window.__rbYouTubeCompat) {
    return;
  }
  window.__rbYouTubeCompat = true;

  const OVERLAY_ID = 'rb-youtube-fallback';
  let currentVideoId = null;
  let attachTimer = 0;
  let resolving = false;
  let lastPlayability = null;
  let lastPlayer = null;
  let playerWait = 0;

  const videoIdFromLocation = () => {
    try {
      const url = new URL(location.href);
      if (url.searchParams.get('v')) return url.searchParams.get('v');
      const parts = url.pathname.split('/').filter(Boolean);
      if (parts[0] === 'embed' || parts[0] === 'shorts' || parts[0] === 'live') {
        return parts[1] || null;
      }
    } catch (_) {}
    return null;
  };

  const ytcfgGet = (key) => {
    try {
      if (window.ytcfg && typeof window.ytcfg.get === 'function') {
        return window.ytcfg.get(key);
      }
      return window.ytcfg && window.ytcfg.data_ && window.ytcfg.data_[key];
    } catch (_) {
      return undefined;
    }
  };

  const innertubeKey = () => ytcfgGet('INNERTUBE_API_KEY') || '';

  const visitorData = () => {
    const ctx = ytcfgGet('INNERTUBE_CONTEXT') || {};
    return (
      (ctx.client && ctx.client.visitorData) ||
      ytcfgGet('EOM_VISITOR_DATA') ||
      ytcfgGet('VISITOR_DATA') ||
      ''
    );
  };

  const mimeOf = (fmt) => String((fmt && fmt.mimeType) || '');

  const progressiveFrom = (player) => {
    const formats = (((player || {}).streamingData || {}).formats) || [];
    const playable = formats.filter((fmt) => {
      if (!fmt || !fmt.url) return false;
      const mime = mimeOf(fmt);
      return mime.indexOf('video/mp4') === 0 || mime.indexOf('video/webm') === 0;
    });
    playable.sort((a, b) => (b.height || 0) - (a.height || 0) || (b.bitrate || 0) - (a.bitrate || 0));
    return playable[0] || null;
  };

  const adaptiveFrom = (player) => {
    const formats = (((player || {}).streamingData || {}).adaptiveFormats) || [];
    const videos = formats.filter((fmt) => {
      if (!fmt || !fmt.url) return false;
      const mime = mimeOf(fmt);
      return mime.indexOf('video/mp4') === 0 || mime.indexOf('video/webm') === 0;
    });
    const audios = formats.filter((fmt) => {
      if (!fmt || !fmt.url) return false;
      const mime = mimeOf(fmt);
      return mime.indexOf('audio/mp4') === 0 || mime.indexOf('audio/webm') === 0;
    });
    const scoreVideo = (fmt) => {
      const height = fmt.height || 0;
      const capped = height > 0 && height <= 720 ? 1000 + height : height;
      const mp4 = mimeOf(fmt).indexOf('video/mp4') === 0 ? 50 : 0;
      return capped + mp4;
    };
    videos.sort((a, b) => scoreVideo(b) - scoreVideo(a) || (b.bitrate || 0) - (a.bitrate || 0));
    audios.sort((a, b) => {
      const mp4 = mimeOf(b).indexOf('audio/mp4') === 0 ? 1 : 0;
      const mp4a = mimeOf(a).indexOf('audio/mp4') === 0 ? 1 : 0;
      return mp4 - mp4a || (b.bitrate || 0) - (a.bitrate || 0);
    });
    if (!videos[0]) return null;
    return { video: videos[0], audio: audios[0] || null };
  };

  const hlsFrom = (player) => {
    const url = (((player || {}).streamingData || {}).hlsManifestUrl) || '';
    return url || null;
  };

  const catalogFrom = (player) => {
    const streaming = ((player || {}).streamingData) || {};
    const mapFmt = (fmt) => ({
      url: fmt.url,
      mime: fmt.mimeType || '',
      height: fmt.height || null,
      bitrate: fmt.bitrate || null,
      quality: fmt.qualityLabel || (fmt.height ? fmt.height + 'p' : null),
    });
    return {
      started: true,
      title: (((player || {}).videoDetails) || {}).title || document.title || '',
      progressive: (streaming.formats || []).filter((fmt) => fmt && fmt.url).map(mapFmt),
      videos: (streaming.adaptiveFormats || [])
        .filter((fmt) => fmt && fmt.url && String(fmt.mimeType || '').indexOf('video/') === 0)
        .map(mapFmt),
      audios: (streaming.adaptiveFormats || [])
        .filter((fmt) => fmt && fmt.url && String(fmt.mimeType || '').indexOf('audio/') === 0)
        .map(mapFmt),
    };
  };

  const streamsFrom = (player) => {
    if (!player) return null;
    if (player.playabilityStatus) {
      lastPlayability = player.playabilityStatus;
    }
    lastPlayer = player;
    const progressive = progressiveFrom(player);
    if (progressive) return { kind: 'progressive', url: progressive.url };
    const hls = hlsFrom(player);
    if (hls) return { kind: 'hls', url: hls };
    const adaptive = adaptiveFrom(player);
    if (adaptive) {
      return {
        kind: 'adaptive',
        videoUrl: adaptive.video.url,
        audioUrl: adaptive.audio && adaptive.audio.url,
      };
    }
    return null;
  };

  const playerResponseFromPage = () => {
    if (window.ytInitialPlayerResponse) return window.ytInitialPlayerResponse;
    try {
      const player = window.ytplayer || {};
      const args = (player.config && player.config.args) || {};
      if (args.raw_player_response) return args.raw_player_response;
      if (typeof args.player_response === 'string') {
        return JSON.parse(args.player_response);
      }
    } catch (_) {}
    return null;
  };

  const fetchPlayer = async (videoId, client) => {
    const key = innertubeKey();
    const endpoint =
      'https://www.youtube.com/youtubei/v1/player?prettyPrint=false' +
      (key ? '&key=' + encodeURIComponent(key) : '');
    const context = {
      client: Object.assign(
        {
          hl: 'en',
          gl: 'US',
          visitorData: visitorData() || undefined,
        },
        client.body,
      ),
    };
    const headers = { 'content-type': 'application/json' };
    if (client.name) headers['x-youtube-client-name'] = String(client.name);
    if (client.body && client.body.clientVersion) {
      headers['x-youtube-client-version'] = client.body.clientVersion;
    }
    const response = await Promise.race([
      fetch(endpoint, {
        method: 'POST',
        credentials: 'include',
        headers,
        body: JSON.stringify({
          context,
          videoId,
          contentCheckOk: true,
          racyCheckOk: true,
        }),
      }),
      new Promise((_, reject) => {
        setTimeout(() => reject(new Error('innertube timeout')), 8000);
      }),
    ]);
    if (!response.ok) return null;
    return response.json();
  };

  const innertubeClients = () => [
    {
      name: 5,
      body: {
        clientName: 'IOS',
        clientVersion: '21.26.4',
        deviceMake: 'Apple',
        deviceModel: 'iPhone16,2',
        userAgent:
          'com.google.ios.youtube/21.26.4 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)',
        osName: 'iPhone',
        osVersion: '18.3.2.22D82',
      },
    },
    {
      name: 3,
      body: {
        clientName: 'ANDROID',
        clientVersion: '21.26.364',
        androidSdkVersion: 30,
        userAgent: 'com.google.android.youtube/21.26.364 (Linux; U; Android 11) gzip',
        osName: 'Android',
        osVersion: '11',
      },
    },
    {
      name: 1,
      body: {
        clientName: 'WEB',
        clientVersion: ytcfgGet('INNERTUBE_CLIENT_VERSION') || '2.20251225.00.00',
      },
    },
  ];

  const resolveStreams = async (videoId) => {
    lastPlayability = null;
    const fromPage = streamsFrom(playerResponseFromPage());
    if (fromPage) return fromPage;

    for (const client of innertubeClients()) {
      try {
        const player = await fetchPlayer(videoId, client);
        const streams = streamsFrom(player);
        if (streams) return streams;
      } catch (_) {}
    }
    return null;
  };

  const playerRoot = () =>
    document.getElementById('movie_player') ||
    document.getElementById('player') ||
    document.querySelector('.html5-video-player') ||
    document.querySelector('#player-container') ||
    document.body;

  const ensureOverlay = () => {
    let overlay = document.getElementById(OVERLAY_ID);
    const root = playerRoot();
    if (overlay) {
      if (overlay.parentNode !== root && root) {
        root.appendChild(overlay);
      }
      return overlay;
    }
    overlay = document.createElement('div');
    overlay.id = OVERLAY_ID;
    overlay.setAttribute('data-rb-youtube', 'fallback');
    overlay.style.cssText =
      'position:absolute;inset:0;z-index:2147483646;background:#000;display:flex;align-items:center;justify-content:center;';
    const rootStyle = window.getComputedStyle(root);
    if (rootStyle.position === 'static') {
      root.style.position = 'relative';
    }
    root.appendChild(overlay);
    return overlay;
  };

  const stopYouTubePlayer = () => {
    try {
      const player = document.getElementById('movie_player');
      if (player && typeof player.stopVideo === 'function') player.stopVideo();
      if (player && typeof player.pauseVideo === 'function') player.pauseVideo();
    } catch (_) {}
    document.querySelectorAll('video').forEach((video) => {
      if (video.closest('#' + OVERLAY_ID)) return;
      try {
        video.pause();
      } catch (_) {}
    });
  };

  const clearNode = (node) => {
    while (node.firstChild) node.removeChild(node.firstChild);
  };

  const showMessage = (message) => {
    const overlay = ensureOverlay();
    clearNode(overlay);
    const note = document.createElement('div');
    note.style.cssText =
      'color:#fff;font:14px/1.4 sans-serif;padding:16px;text-align:center;max-width:36em;';
    note.textContent = message;
    overlay.appendChild(note);
  };

  const playErrorMessage = () => {
    const status = lastPlayability || {};
    const reason = status.reason || (status.status && status.status !== 'OK' ? status.status : '');
    if (reason) {
      return 'YouTube did not return a playable stream: ' + reason;
    }
    return 'This browser cannot play YouTube adaptive streams (no Media Source Extensions). No progressive or adaptive MP4/WebM stream was available for this video.';
  };

  const bindAvSync = (video, audio) => {
    if (!audio) return;
    const syncTime = () => {
      if (Math.abs((audio.currentTime || 0) - (video.currentTime || 0)) > 0.35) {
        try {
          audio.currentTime = video.currentTime;
        } catch (_) {}
      }
    };
    video.addEventListener('play', () => {
      audio.play().catch(() => {});
    });
    video.addEventListener('pause', () => {
      audio.pause();
    });
    video.addEventListener('seeking', syncTime);
    video.addEventListener('seeked', syncTime);
    video.addEventListener('ratechange', () => {
      audio.playbackRate = video.playbackRate;
    });
    video.addEventListener('timeupdate', syncTime);
    video.addEventListener('volumechange', () => {
      audio.muted = video.muted;
      audio.volume = video.volume;
    });
  };

  const attachStreams = (streams) => {
    stopYouTubePlayer();
    const overlay = ensureOverlay();
    clearNode(overlay);
    const video = document.createElement('video');
    video.controls = true;
    video.playsInline = true;
    video.setAttribute('playsinline', '');
    video.style.cssText = 'width:100%;height:100%;background:#000;';
    overlay.appendChild(video);

    if (streams.kind === 'adaptive') {
      video.src = streams.videoUrl;
      video.muted = false;
      if (streams.audioUrl) {
        const audio = document.createElement('audio');
        audio.src = streams.audioUrl;
        audio.preload = 'auto';
        overlay.appendChild(audio);
        bindAvSync(video, audio);
      }
    } else {
      video.src = streams.url;
    }

    const play = () => {
      video.play().catch(() => {});
    };
    overlay.addEventListener('click', play, { once: true });
    if (lastPlayer) {
      window.__rbYouTubeMedia = catalogFrom(lastPlayer);
    }
    play();
  };

  const attach = async () => {
    const videoId = videoIdFromLocation();
    if (!videoId) {
      const overlay = document.getElementById(OVERLAY_ID);
      if (overlay) overlay.remove();
      currentVideoId = null;
      lastPlayer = null;
      window.__rbYouTubeMedia = null;
      return;
    }
    if (resolving) return;
    if (!document.getElementById('movie_player') && !document.getElementById('player')) {
      playerWait += 1;
      if (playerWait < 20) {
        scheduleAttach();
        return;
      }
    } else {
      playerWait = 0;
    }
    const overlayNow = document.getElementById(OVERLAY_ID);
    if (currentVideoId === videoId && overlayNow) {
      const existing = overlayNow.querySelector('video');
      if (existing && existing.src) return;
      if (overlayNow.getAttribute('data-rb-state') === 'error') return;
    }
    resolving = true;
    currentVideoId = videoId;
    const overlay = ensureOverlay();
    overlay.setAttribute('data-rb-state', 'loading');
    try {
      showMessage('Loading YouTube stream...');
      const streams = await resolveStreams(videoId);
      if (currentVideoId !== videoId) return;
      if (!streams) {
        overlay.setAttribute('data-rb-state', 'error');
        showMessage(playErrorMessage());
        return;
      }
      overlay.setAttribute('data-rb-state', 'playing');
      attachStreams(streams);
    } catch (_) {
      overlay.setAttribute('data-rb-state', 'error');
      try {
        showMessage(playErrorMessage());
      } catch (_) {}
    } finally {
      resolving = false;
    }
  };

  const scheduleAttach = () => {
    if (attachTimer) clearTimeout(attachTimer);
    attachTimer = setTimeout(() => {
      attachTimer = 0;
      attach();
    }, 250);
  };

  scheduleAttach();
  document.addEventListener('yt-navigate-finish', scheduleAttach);
  window.addEventListener('yt-navigate-finish', scheduleAttach);
  window.addEventListener('popstate', scheduleAttach);
  setInterval(() => {
    const videoId = videoIdFromLocation();
    if (videoId !== currentVideoId) {
      scheduleAttach();
      return;
    }
    if (!videoId || resolving) return;
    const overlay = document.getElementById(OVERLAY_ID);
    if (!overlay) {
      currentVideoId = null;
      scheduleAttach();
      return;
    }
    const root = playerRoot();
    if (root && overlay.parentNode !== root) {
      root.appendChild(overlay);
    }
  }, 1000);
})();
