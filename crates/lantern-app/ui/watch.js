(() => {
  const canvas = document.getElementById('screen');
  const ctx = canvas.getContext('2d', { alpha: false, desynchronized: true });
  const hud = document.getElementById('hud');
  const dot = document.getElementById('dot');
  const statusEl = document.getElementById('status-text');
  const statsEl = document.getElementById('stats');
  const bannerEl = document.getElementById('banner');
  const kbdTrap = document.getElementById('kbd-trap');

  const selRes = document.getElementById('sel-res');
  const selFps = document.getElementById('sel-fps');
  const selCodec = document.getElementById('sel-codec');
  const selBitrate = document.getElementById('sel-bitrate');
  const btnApply = document.getElementById('btn-apply');
  const btnTouch = document.getElementById('btn-touch');
  const btnAudio = document.getElementById('btn-audio');
  const btnVpad = document.getElementById('btn-vpad');
  const vpadEl = document.getElementById('vpad');
  const btnKbd = document.getElementById('btn-kbd');
  const btnClip = document.getElementById('btn-clip');
  const btnIdr = document.getElementById('btn-idr');
  const lobbyModal = document.getElementById('lobby-modal');
  const lobbyName = document.getElementById('lobby-name');
  const lobbyStatus = document.getElementById('lobby-status');
  const btnKnock = document.getElementById('btn-knock');
  const clipModal = document.getElementById('clip-modal');
  const clipText = document.getElementById('clip-text');
  const clipStatus = document.getElementById('clip-status');
  const btnClipPush = document.getElementById('btn-clip-push');
  const btnClipPull = document.getElementById('btn-clip-pull');
  const btnClipClose = document.getElementById('btn-clip-close');
  const btnFull = document.getElementById('btn-full');
  const btnToggleHud = document.getElementById('btn-toggle-hud');

  function showBanner(msg) {
    if (!msg) {
      bannerEl.hidden = true;
      bannerEl.textContent = '';
    } else {
      bannerEl.hidden = false;
      bannerEl.textContent = msg;
    }
  }

  function setStatus(state, text) {
    dot.className = 'dot' + (state === 'ok' ? ' ok' : state === 'err' ? ' err' : '');
    statusEl.textContent = text;
  }

  if (!('VideoDecoder' in window)) {
    setStatus('err', 'Thiếu WebCodecs');
    if (!window.isSecureContext) {
      const httpsUrl = `https://${location.hostname}:4175/watch`;
      showBanner(`Trình duyệt yêu cầu HTTPS cho WebCodecs. Hãy mở: ${httpsUrl}`);
    } else {
      showBanner('Trình duyệt này chưa hỗ trợ WebCodecs VideoDecoder (cần Chrome/Edge 94+ hoặc Safari 16.4+).');
    }
    return;
  }

  let ws = null;
  const pageParams = new URLSearchParams(location.search);
  const remoteSessionId = pageParams.get('remote') || '';
  const remoteTransport = pageParams.get('transport') || '';
  let activeWsToken = pageParams.get('token') || '';
  if (remoteTransport === 'wss-relay' && selBitrate) {
    selBitrate.value = '4000';
  }
  let wsOpenedOnce = false;
  let lobbyActive = false;
  let lobbyPollTimer = null;
  let videoDecoder = null;
  let activeCodec = -1;
  let needKeyframe = true;
  let pendingFrame = null;
  let rafScheduled = false;

  let decodedFrames = 0;
  let renderedFrames = 0;
  let bytesThisSec = 0;
  let lastStatAt = performance.now();

  let relativeTouch = false;
  let audioEnabled = true;
  let audioCtx = null;
  let audioDelayNode = null;
  let audioDecoder = null;
  let nextAudioTime = 0;

  let activeTouches = new Map();
  let activeTouchId = null;
  let lastTouchX = 0;
  let lastTouchY = 0;
  let touchMoved = false;
  let twoFingerLastY = null;
  let twoFingerMoved = false;

  let rttMs = 0;
  let hostBitrateKbps = Number(selBitrate.value) || 12000;
  let abrCurKbps = hostBitrateKbps;
  let abrHighRttTicks = 0;
  let abrCleanTicks = 0;

  function renderLoop() {
    rafScheduled = false;
    if (!pendingFrame) return;
    const frame = pendingFrame;
    pendingFrame = null;
    if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
      canvas.width = frame.displayWidth;
      canvas.height = frame.displayHeight;
    }
    ctx.drawImage(frame, 0, 0, canvas.width, canvas.height);
    frame.close();
    renderedFrames++;
  }

  function scheduleRender(frame) {
    if (pendingFrame) pendingFrame.close();
    pendingFrame = frame;
    if (!rafScheduled) {
      rafScheduled = true;
      requestAnimationFrame(renderLoop);
    }
  }

  async function pickVideoCodecString(codecId) {
    const candidates = codecId === 1
      ? ['hvc1.1.6.L120.90', 'hev1.1.6.L120.90', 'hvc1.1.6.L93.B0']
      : ['avc1.64002A', 'avc1.4D4028', 'avc1.42E01F'];
    for (const codec of candidates) {
      try {
        const res = await VideoDecoder.isConfigSupported({
          codec,
          optimizeForLatency: true,
          hardwareAcceleration: 'prefer-hardware',
        });
        if (res.supported) return codec;
      } catch (_) {}
    }
    return candidates[0];
  }

  async function ensureVideoDecoder(codecId) {
    if (videoDecoder && activeCodec === codecId && videoDecoder.state === 'configured') {
      return;
    }
    if (videoDecoder) {
      try { videoDecoder.close(); } catch (_) {}
      videoDecoder = null;
    }
    activeCodec = codecId;
    needKeyframe = true;
    const codecStr = await pickVideoCodecString(codecId);
    videoDecoder = new VideoDecoder({
      output(frame) {
        decodedFrames++;
        scheduleRender(frame);
      },
      error(err) {
        console.warn('VideoDecoder error:', err);
        needKeyframe = true;
        sendCmd({ t: 'idr' });
      },
    });
    videoDecoder.configure({
      codec: codecStr,
      optimizeForLatency: true,
      hardwareAcceleration: 'prefer-hardware',
    });
  }

  function ensureAudioDecoder() {
    if (!audioEnabled || !('AudioDecoder' in window)) return;
    if (!audioCtx) {
      const AC = window.AudioContext || window.webkitAudioContext;
      if (!AC) return;
      audioCtx = new AC({ sampleRate: 48000, latencyHint: 'interactive' });
      if (audioCtx.createDelay) {
        audioDelayNode = audioCtx.createDelay(0.25);
        audioDelayNode.delayTime.setValueAtTime(0.025, audioCtx.currentTime);
        audioDelayNode.connect(audioCtx.destination);
      }
      nextAudioTime = audioCtx.currentTime;
    }
    if (audioCtx.state === 'suspended') {
      audioCtx.resume().catch(() => {});
    }
    if (audioDelayNode) {
      const targetDelay = rttMs > 40 ? 0.055 : 0.020;
      audioDelayNode.delayTime.setTargetAtTime(targetDelay, audioCtx.currentTime, 0.2);
    }
    if (audioDecoder && audioDecoder.state === 'configured') return;
    audioDecoder = new AudioDecoder({
      output(audioData) {
        if (!audioCtx || audioCtx.state !== 'running') {
          audioData.close();
          return;
        }
        const frames = audioData.numberOfFrames;
        const ch = audioData.numberOfChannels;
        const buf = audioCtx.createBuffer(ch, frames, audioData.sampleRate);
        for (let c = 0; c < ch; c++) {
          const out = buf.getChannelData(c);
          audioData.copyTo(out, { planeIndex: c, format: 'f32-planar' });
        }
        audioData.close();
        const now = audioCtx.currentTime;
        if (nextAudioTime < now - 0.015 || nextAudioTime > now + 0.09) {
          nextAudioTime = now + 0.015;
        }
        const src = audioCtx.createBufferSource();
        src.buffer = buf;
        src.connect(audioDelayNode || audioCtx.destination);
        src.start(nextAudioTime);
        nextAudioTime += buf.duration;
      },
      error(err) {
        console.warn('AudioDecoder error:', err);
      },
    });
    audioDecoder.configure({
      codec: 'opus',
      sampleRate: 48000,
      numberOfChannels: 2,
    });
  }

  function sendCmd(obj) {
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify(obj));
    }
  }

  function startStream() {
    const [w, h] = selRes.value.split('x').map(Number);
    const fps = Number(selFps.value);
    const codec = Number(selCodec.value);
    const bitrate = Number(selBitrate.value);
    abrCurKbps = bitrate;
    hostBitrateKbps = bitrate;
    abrHighRttTicks = 0;
    abrCleanTicks = 0;
    needKeyframe = true;
    sendCmd({ t: 'start', w, h, fps, codec, bitrate });
  }

  let codecSwitchQueue = Promise.resolve();

  function wsQuerySuffix() {
    const q = new URLSearchParams(location.search);
    if (activeWsToken) q.set('token', activeWsToken);
    const s = q.toString();
    return s ? '?' + s : '';
  }

  async function enterWaitLobby() {
    if (lobbyActive) return;
    lobbyActive = true;
    setStatus('warn', 'Chờ chủ phòng duyệt...');
    if (lobbyModal) lobbyModal.hidden = false;
  }

  async function startGuestKnock() {
    if (!lobbyStatus || !btnKnock) return;
    btnKnock.disabled = true;
    lobbyStatus.textContent = 'Đang gửi yêu cầu tới chủ phòng...';
    try {
      const res = await fetch('/api/guest/knock', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ client_name: (lobbyName?.value || 'Khách Web').trim() }),
      });
      const data = await res.json();
      if (data.status === 'approved' && data.guestToken) {
        activeWsToken = data.guestToken;
        lobbyActive = false;
        if (lobbyModal) lobbyModal.hidden = true;
        btnKnock.disabled = false;
        connectWs();
        return;
      }
      const reqId = data.requestId;
      lobbyStatus.textContent = 'Đã gửi! Đang chờ Host bấm Chấp nhận...';
      clearInterval(lobbyPollTimer);
      lobbyPollTimer = setInterval(async () => {
        try {
          const pr = await fetch('/api/guest/poll?id=' + encodeURIComponent(reqId));
          const pd = await pr.json();
          if (pd.status === 'approved' && pd.guestToken) {
            clearInterval(lobbyPollTimer);
            activeWsToken = pd.guestToken;
            lobbyActive = false;
            if (lobbyModal) lobbyModal.hidden = true;
            btnKnock.disabled = false;
            connectWs();
          } else if (pd.status === 'rejected') {
            clearInterval(lobbyPollTimer);
            lobbyStatus.textContent = 'Chủ phòng đã từ chối yêu cầu tham gia.';
            btnKnock.disabled = false;
          }
        } catch (_) {}
      }, 1200);
    } catch (err) {
      lobbyStatus.textContent = 'Không gửi được yêu cầu: ' + err.message;
      btnKnock.disabled = false;
    }
  }

  function connectWs() {
    if (lobbyActive) return;
    if (ws && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) {
      try { ws.close(); } catch (_) {}
    }
    const proto = location.protocol === 'https:' ? 'wss://' : 'ws://';
    const wsPath = remoteSessionId
      ? `/ws/remote/${encodeURIComponent(remoteSessionId)}`
      : '/ws' + wsQuerySuffix();
    ws = new WebSocket(proto + location.host + wsPath);
    ws.binaryType = 'arraybuffer';

    ws.onopen = () => {
      wsOpenedOnce = true;
      lobbyActive = false;
      if (lobbyModal) lobbyModal.hidden = true;
      needKeyframe = true;
      const modeLabel = remoteTransport === 'p2p-udp'
        ? 'Đã kết nối · P2P Direct (UDP)'
        : remoteTransport === 'wss-relay'
          ? 'Đã kết nối · Cloudflare Relay (WSS)'
          : 'Đã kết nối';
      setStatus('ok', modeLabel);
      showBanner('');
      startStream();
    };

    ws.onclose = async () => {
      if (remoteSessionId) {
        setStatus('err', 'Phiên từ xa đã ngắt kết nối');
        showBanner('Phiên WAN đã đóng. Quay lại Trang chính để kết nối lại.');
        return;
      }
      if (!wsOpenedOnce && !lobbyActive) {
        try {
          const r = await fetch('/api/guest/info');
          if (r.ok) {
            const info = await r.json();
            if (info.hostAcceptRequired) {
              await enterWaitLobby();
              return;
            }
          }
        } catch (_) {}
      }
      setStatus('err', 'Mất kết nối — thử lại...');
      if (!lobbyActive) setTimeout(connectWs, 1500);
    };

    ws.onerror = () => {
      setStatus('err', 'Lỗi WebSocket');
    };

    ws.onmessage = (ev) => {
      if (typeof ev.data === 'string') {
        try {
          const msg = JSON.parse(ev.data);
          if (msg.t === 'pong' && typeof msg.ts === 'number') {
            rttMs = Math.max(0, Math.round(performance.now() - msg.ts));
            if (typeof msg.bitrateKbps === 'number' && msg.bitrateKbps > 0) {
              hostBitrateKbps = msg.bitrateKbps;
            }
          } else if (msg.t === 'clip' && typeof msg.text === 'string') {
            if (clipText) clipText.value = msg.text;
            if (clipStatus) clipStatus.textContent = `Đã nhận ${msg.text.length} ký tự từ Host.`;
          }
        } catch (_) {}
        return;
      }
      if (!(ev.data instanceof ArrayBuffer) || ev.data.byteLength <= 12) return;
      bytesThisSec += ev.data.byteLength;
      const view = new DataView(ev.data);
      const kind = view.getUint8(0);
      const flags = view.getUint8(1);
      const codec = view.getUint8(2);
      const tsUs = Number(view.getBigUint64(4, true));
      const payload = new Uint8Array(ev.data, 12);

      if (kind === 1) {
        const isKey = (flags & 1) !== 0;
        codecSwitchQueue = codecSwitchQueue
          .then(async () => {
            await ensureVideoDecoder(codec);
            if (needKeyframe && !isKey) return;
            if (!videoDecoder || videoDecoder.state !== 'configured') return;
            if (videoDecoder.decodeQueueSize > 6 && !isKey) {
              needKeyframe = true;
              sendCmd({ t: 'idr' });
              return;
            }
            needKeyframe = false;
            videoDecoder.decode(new EncodedVideoChunk({
              type: isKey ? 'key' : 'delta',
              timestamp: tsUs,
              data: payload,
            }));
          })
          .catch((err) => {
            console.warn('WebCodecs decode error:', err);
            needKeyframe = true;
            sendCmd({ t: 'idr' });
          });
      } else if (kind === 2 && audioEnabled) {
        ensureAudioDecoder();
        if (audioDecoder && audioDecoder.state === 'configured') {
          try {
            audioDecoder.decode(new EncodedAudioChunk({
              type: 'key',
              timestamp: tsUs,
              data: payload,
            }));
          } catch (_) {}
        }
      }
    };
  }

  setInterval(() => {
    const now = performance.now();
    const dt = (now - lastStatAt) / 1000;
    if (dt <= 0) return;
    const fps = Math.round(renderedFrames / dt);
    const mbps = ((bytesThisSec * 8) / (dt * 1e6)).toFixed(1);
    const cName = activeCodec === 1 ? 'HEVC' : 'H.264';
    const rttTxt = rttMs > 0 ? ` | ${rttMs}ms` : '';
    statsEl.textContent = `${cName} | ${fps} FPS | ${mbps} Mbps${rttTxt}`;
    decodedFrames = 0;
    renderedFrames = 0;
    bytesThisSec = 0;
    lastStatAt = now;
  }, 1000);

  // VDO.Ninja-style 2s stats probe: fast 4s step-down on congestion, slow 16s recovery
  setInterval(() => {
    if (!ws || ws.readyState !== WebSocket.OPEN) return;
    sendCmd({ t: 'ping', ts: performance.now() });
    const q = videoDecoder ? videoDecoder.decodeQueueSize : 0;
    const maxKbps = Number(selBitrate.value) || 12000;
    const minKbps = Math.max(1500, Math.round(maxKbps / 4));
    if (rttMs > 75 || q >= 4) {
      abrHighRttTicks++;
      abrCleanTicks = 0;
      if (abrHighRttTicks >= 2 && abrCurKbps > minKbps) {
        abrCurKbps = Math.max(minKbps, Math.round(abrCurKbps * 0.75));
        sendCmd({ t: 'abr', kbps: abrCurKbps });
        abrHighRttTicks = 0;
      }
    } else {
      abrHighRttTicks = 0;
      abrCleanTicks++;
      if (abrCleanTicks >= 8 && abrCurKbps < maxKbps) {
        abrCurKbps = Math.min(maxKbps, abrCurKbps + Math.max(500, Math.round(maxKbps * 0.1)));
        sendCmd({ t: 'abr', kbps: abrCurKbps });
        abrCleanTicks = 0;
      }
    }
  }, 2000);

  document.addEventListener('visibilitychange', () => {
    if (!document.hidden) {
      if (!ws || ws.readyState !== WebSocket.OPEN) {
        connectWs();
      } else {
        needKeyframe = true;
        sendCmd({ t: 'idr' });
      }
    }
  });
  if (navigator.connection && navigator.connection.addEventListener) {
    navigator.connection.addEventListener('change', () => {
      if (ws) {
        try { ws.close(); } catch (_) {}
      }
    });
  }

  function mapClientToNorm(clientX, clientY) {
    const rect = canvas.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return null;
    const nx = Math.max(0, Math.min(1, (clientX - rect.left) / rect.width));
    const ny = Math.max(0, Math.min(1, (clientY - rect.top) / rect.height));
    return {
      x: Math.round(nx * 65535),
      y: Math.round(ny * 65535),
    };
  }

  let accRelX = 0;
  let accRelY = 0;

  canvas.addEventListener('pointerdown', (e) => {
    try { canvas.setPointerCapture(e.pointerId); } catch (_) {}
    if (audioCtx && audioCtx.state === 'suspended') {
      audioCtx.resume().catch(() => {});
    }
    if (e.pointerType === 'touch') {
      activeTouches.set(e.pointerId, { x: e.clientX, y: e.clientY });
      if (activeTouches.size === 2) {
        activeTouchId = null;
        const pts = Array.from(activeTouches.values());
        twoFingerLastY = (pts[0].y + pts[1].y) * 0.5;
        twoFingerMoved = false;
        return;
      }
      if (activeTouchId === null) {
        activeTouchId = e.pointerId;
        lastTouchX = e.clientX;
        lastTouchY = e.clientY;
        accRelX = 0;
        accRelY = 0;
        touchMoved = false;
        if (!relativeTouch) {
          const pos = mapClientToNorm(e.clientX, e.clientY);
          if (pos) {
            sendCmd({ t: 'abs', x: pos.x, y: pos.y });
            sendCmd({ t: 'btn', b: 1, d: true });
          }
        }
      }
      return;
    }
    const pos = mapClientToNorm(e.clientX, e.clientY);
    if (pos) sendCmd({ t: 'abs', x: pos.x, y: pos.y });
    const btn = e.button === 2 ? 3 : e.button === 1 ? 2 : 1;
    sendCmd({ t: 'btn', b: btn, d: true });
  });

  canvas.addEventListener('pointermove', (e) => {
    if (e.pointerType === 'touch') {
      if (activeTouches.has(e.pointerId)) {
        activeTouches.set(e.pointerId, { x: e.clientX, y: e.clientY });
      }
      if (activeTouches.size >= 2 && twoFingerLastY !== null) {
        const pts = Array.from(activeTouches.values());
        const midY = (pts[0].y + pts[1].y) * 0.5;
        const delta = midY - twoFingerLastY;
        if (Math.abs(delta) >= 12) {
          twoFingerMoved = true;
          twoFingerLastY = midY;
          sendCmd({ t: 'wheel', dy: delta > 0 ? 1 : -1 });
        }
        return;
      }
      if (e.pointerId !== activeTouchId) return;
      accRelX += (e.clientX - lastTouchX) * 1.4;
      accRelY += (e.clientY - lastTouchY) * 1.4;
      const dx = Math.trunc(accRelX);
      const dy = Math.trunc(accRelY);
      accRelX -= dx;
      accRelY -= dy;
      if (Math.abs(e.clientX - lastTouchX) > 1 || Math.abs(e.clientY - lastTouchY) > 1) touchMoved = true;
      lastTouchX = e.clientX;
      lastTouchY = e.clientY;
      if (relativeTouch) {
        if (dx !== 0 || dy !== 0) sendCmd({ t: 'rel', dx, dy });
      } else {
        const pos = mapClientToNorm(e.clientX, e.clientY);
        if (pos) sendCmd({ t: 'abs', x: pos.x, y: pos.y });
      }
      return;
    }
    const pos = mapClientToNorm(e.clientX, e.clientY);
    if (pos) sendCmd({ t: 'abs', x: pos.x, y: pos.y });
  });

  function finishPointer(e) {
    if (e.pointerType === 'touch') {
      const wasTwoFinger = activeTouches.size >= 2;
      activeTouches.delete(e.pointerId);
      if (wasTwoFinger) {
        if (!twoFingerMoved) {
          sendCmd({ t: 'btn', b: 3, d: true });
          sendCmd({ t: 'btn', b: 3, d: false });
        }
        if (activeTouches.size === 0) {
          twoFingerLastY = null;
          twoFingerMoved = false;
        }
        return;
      }
      if (e.pointerId !== activeTouchId) return;
      activeTouchId = null;
      if (relativeTouch) {
        if (!touchMoved) {
          sendCmd({ t: 'btn', b: 1, d: true });
          sendCmd({ t: 'btn', b: 1, d: false });
        }
      } else {
        sendCmd({ t: 'btn', b: 1, d: false });
      }
      return;
    }
    const btn = e.button === 2 ? 3 : e.button === 1 ? 2 : 1;
    sendCmd({ t: 'btn', b: btn, d: false });
  }

  canvas.addEventListener('pointerup', finishPointer);
  canvas.addEventListener('pointercancel', finishPointer);
  canvas.addEventListener('contextmenu', (e) => e.preventDefault());
  canvas.addEventListener('wheel', (e) => {
    e.preventDefault();
    const dy = e.deltaY > 0 ? -1 : 1;
    sendCmd({ t: 'wheel', dy });
  }, { passive: false });

  function eventToVk(e) {
    if (e.code === 'ShiftLeft' || e.code === 'ShiftRight') return 0x10;
    if (e.code === 'ControlLeft' || e.code === 'ControlRight') return 0x11;
    if (e.code === 'AltLeft' || e.code === 'AltRight') return 0x12;
    if (e.code === 'Enter') return 0x0D;
    if (e.code === 'Escape') return 0x1B;
    if (e.code === 'Backspace') return 0x08;
    if (e.code === 'Tab') return 0x09;
    if (e.code === 'Space') return 0x20;
    if (e.keyCode && e.keyCode > 0) return e.keyCode;
    return 0;
  }

  window.addEventListener('keydown', (e) => {
    if (document.activeElement && document.activeElement.tagName === 'SELECT') return;
    const vk = eventToVk(e);
    if (!vk) return;
    e.preventDefault();
    sendCmd({ t: 'key', vk, d: true });
  });

  window.addEventListener('keyup', (e) => {
    if (document.activeElement && document.activeElement.tagName === 'SELECT') return;
    const vk = eventToVk(e);
    if (!vk) return;
    e.preventDefault();
    sendCmd({ t: 'key', vk, d: false });
  });

  window.addEventListener('blur', () => {
    activeTouchId = null;
    sendCmd({ t: 'btn', b: 1, d: false });
    sendCmd({ t: 'btn', b: 2, d: false });
    sendCmd({ t: 'btn', b: 3, d: false });
    for (const vk of [0x10, 0x11, 0x12]) {
      sendCmd({ t: 'key', vk, d: false });
    }
  });

  btnApply.addEventListener('click', startStream);
  btnIdr.addEventListener('click', () => {
    needKeyframe = true;
    sendCmd({ t: 'idr' });
  });
  btnTouch.addEventListener('click', () => {
    relativeTouch = !relativeTouch;
    btnTouch.textContent = relativeTouch ? 'Touch: Trackpad' : 'Touch: Tuyệt đối';
  });
  btnAudio.addEventListener('click', () => {
    audioEnabled = !audioEnabled;
    btnAudio.textContent = audioEnabled ? 'Âm thanh: Bật' : 'Âm thanh: Tắt';
    if (audioEnabled) ensureAudioDecoder();
  });
  let vpadState = { btns: 0, lt: 0, rt: 0, lx: 0, ly: 0, rx: 0, ry: 0 };
  function emitVpad() {
    sendCmd({ t: 'pad', idx: 0, ...vpadState });
  }
  btnVpad?.addEventListener('click', () => {
    if (!vpadEl) return;
    vpadEl.hidden = !vpadEl.hidden;
    btnVpad.classList.toggle('primary', !vpadEl.hidden);
  });
  vpadEl?.querySelectorAll('.vpad-btn').forEach((btn) => {
    const mask = Number(btn.getAttribute('data-mask') || 0);
    const trig = btn.getAttribute('data-trigger');
    const setActive = (down) => {
      btn.classList.toggle('active', down);
      if (mask) vpadState.btns = down ? (vpadState.btns | mask) : (vpadState.btns & ~mask);
      if (trig === 'lt') vpadState.lt = down ? 255 : 0;
      if (trig === 'rt') vpadState.rt = down ? 255 : 0;
      emitVpad();
    };
    btn.addEventListener('pointerdown', (ev) => { ev.stopPropagation(); try { btn.setPointerCapture(ev.pointerId); } catch (_) {} setActive(true); });
    btn.addEventListener('pointerup', (ev) => { ev.stopPropagation(); setActive(false); });
    btn.addEventListener('pointercancel', (ev) => { ev.stopPropagation(); setActive(false); });
  });
  function bindVpadStick(elId, isLeft) {
    const el = document.getElementById(elId);
    if (!el) return;
    const knob = el.querySelector('.vpad-knob');
    let pid = null;
    const updateStick = (cx, cy) => {
      const r = el.getBoundingClientRect();
      const maxR = Math.max(1, r.width * 0.35);
      let dx = cx - (r.left + r.width * 0.5);
      let dy = cy - (r.top + r.height * 0.5);
      const dist = Math.hypot(dx, dy);
      if (dist > maxR) { dx = (dx / dist) * maxR; dy = (dy / dist) * maxR; }
      if (knob) knob.style.transform = `translate(${dx}px, ${dy}px)`;
      const nx = Math.round((dx / maxR) * 32767);
      const ny = Math.round((-dy / maxR) * 32767);
      if (isLeft) { vpadState.lx = nx; vpadState.ly = ny; } else { vpadState.rx = nx; vpadState.ry = ny; }
      emitVpad();
    };
    el.addEventListener('pointerdown', (ev) => { ev.stopPropagation(); pid = ev.pointerId; try { el.setPointerCapture(pid); } catch (_) {} updateStick(ev.clientX, ev.clientY); });
    el.addEventListener('pointermove', (ev) => { if (ev.pointerId === pid) updateStick(ev.clientX, ev.clientY); });
    const reset = (ev) => {
      if (ev.pointerId !== pid) return;
      pid = null;
      if (knob) knob.style.transform = '';
      if (isLeft) { vpadState.lx = 0; vpadState.ly = 0; } else { vpadState.rx = 0; vpadState.ry = 0; }
      emitVpad();
    };
    el.addEventListener('pointerup', reset);
    el.addEventListener('pointercancel', reset);
  }
  bindVpadStick('vpad-stick-l', true);
  bindVpadStick('vpad-stick-r', false);
  btnKbd.addEventListener('click', () => kbdTrap.focus());
  kbdTrap.addEventListener('input', () => {
    const val = kbdTrap.value;
    kbdTrap.value = '';
    for (const ch of val) {
      const code = ch.toUpperCase().charCodeAt(0);
      let vk = 0;
      if ((code >= 65 && code <= 90) || (code >= 48 && code <= 57) || code === 32) {
        vk = code;
      }
      if (vk) {
        sendCmd({ t: 'key', vk, d: true });
        sendCmd({ t: 'key', vk, d: false });
      }
    }
  });
  btnFull.addEventListener('click', () => {
    if (!document.fullscreenElement) {
      document.documentElement.requestFullscreen?.().catch(() => {});
    } else {
      document.exitFullscreen?.().catch(() => {});
    }
  });
  btnToggleHud.addEventListener('click', () => {
    hud.classList.toggle('collapsed');
    btnToggleHud.textContent = hud.classList.contains('collapsed') ? 'Mở' : 'Thu gọn';
  });

  let lastPadState = new Map();
  function pollGamepads() {
    if (ws && ws.readyState === WebSocket.OPEN && navigator.getGamepads) {
      const pads = navigator.getGamepads();
      for (let i = 0; i < 4; i++) {
        const gp = pads[i];
        if (!gp || !gp.connected) {
          if (lastPadState.has(i)) {
            lastPadState.delete(i);
            sendCmd({ t: 'pad', idx: i, btns: 0, lt: 0, rt: 0, lx: 0, ly: 0, rx: 0, ry: 0 });
          }
          continue;
        }
        const b = gp.buttons;
        let btns = 0;
        if (b[0]?.pressed) btns |= 0x1000;
        if (b[1]?.pressed) btns |= 0x2000;
        if (b[2]?.pressed) btns |= 0x4000;
        if (b[3]?.pressed) btns |= 0x8000;
        if (b[4]?.pressed) btns |= 0x0100;
        if (b[5]?.pressed) btns |= 0x0200;
        if (b[8]?.pressed) btns |= 0x0020;
        if (b[9]?.pressed) btns |= 0x0010;
        if (b[10]?.pressed) btns |= 0x0040;
        if (b[11]?.pressed) btns |= 0x0080;
        if (b[12]?.pressed) btns |= 0x0001;
        if (b[13]?.pressed) btns |= 0x0002;
        if (b[14]?.pressed) btns |= 0x0004;
        if (b[15]?.pressed) btns |= 0x0008;
        if (b[16]?.pressed) btns |= 0x0400;
        const lt = Math.round(Math.max(0, Math.min(1, b[6]?.value ?? 0)) * 255);
        const rt = Math.round(Math.max(0, Math.min(1, b[7]?.value ?? 0)) * 255);
        const ax = (v) => {
          const dead = Math.abs(v || 0) < 0.04 ? 0 : v;
          return Math.max(-32767, Math.min(32767, Math.round(dead * 32767)));
        };
        const lx = ax(gp.axes[0]);
        const ly = -ax(gp.axes[1]);
        const rx = ax(gp.axes[2]);
        const ry = -ax(gp.axes[3]);
        const sig = `${btns}:${lt}:${rt}:${lx}:${ly}:${rx}:${ry}`;
        if (lastPadState.get(i) !== sig) {
          lastPadState.set(i, sig);
          sendCmd({ t: 'pad', idx: i, btns, lt, rt, lx, ly, rx, ry });
        }
      }
    }
    requestAnimationFrame(pollGamepads);
  }
  requestAnimationFrame(pollGamepads);

  if (btnKnock) btnKnock.addEventListener('click', () => void startGuestKnock());
  if (btnClip) {
    btnClip.addEventListener('click', () => {
      if (clipModal) clipModal.hidden = false;
      sendCmd({ t: 'get_clip' });
    });
  }
  if (btnClipPull) btnClipPull.addEventListener('click', () => sendCmd({ t: 'get_clip' }));
  if (btnClipPush) {
    btnClipPush.addEventListener('click', () => {
      const txt = clipText ? clipText.value : '';
      sendCmd({ t: 'clip', text: txt });
      if (clipStatus) clipStatus.textContent = `Đã gửi ${txt.length} ký tự sang Host.`;
    });
  }
  if (btnClipClose) btnClipClose.addEventListener('click', () => { if (clipModal) clipModal.hidden = true; });

  connectWs();
})();
