// Signaling uses Lantern's mailbox. The WebRTC peer sends media separately.
const NEGOTIATION_TIMEOUT_MS = 15_000;

function isViewerId(value) {
  return /^[0-9a-f]{32}$/.test(value ?? "");
}

const POLL_INTERVAL_MS = 300;

export function isInvite(value) {
  return /^[A-Za-z0-9_-]{43}$/.test(value ?? "");
}

async function request(origin, path, payload, options = {}) {
  const response = await fetch(origin + "/api/" + path, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
    ...options,
  });
  const data = await response.json();
  if (!response.ok) throw new Error(data.error || "Máy chủ từ chối kết nối.");
  return data;
}

export function createRoom(scope, waiting = false) {
  return request(location.origin, "room", { scope, waiting });
}

function makeViewerId() {
  return [...crypto.getRandomValues(new Uint8Array(16))]
    .map((byte) => byte.toString(16).padStart(2, "0")).join("");
}

function channelFor(origin, token, viewerId, onError, onRoomState) {
  const controller = new AbortController();
  const identity = { token, viewerId };
  let cursor = 0;
  let timer = null;
  let onmessage = null;

  async function poll() {
    try {
      const batch = await request(origin, "poll", { ...identity, cursor }, {
        signal: controller.signal,
      });
      cursor = batch.cursor;
      onRoomState?.(batch);
      for (const data of batch.messages) {
        if (controller.signal.aborted) return;
        await onmessage({ data });
      }
      if (controller.signal.aborted) return;
      if (batch.ended) onError(new Error("Máy phát đã dừng."));
      else timer = setTimeout(poll, POLL_INTERVAL_MS);
    } catch (error) {
      if (!controller.signal.aborted) onError(error);
    }
  }

  return {
    set onmessage(handler) {
      onmessage = handler;
      void poll();
    },
    postMessage(message) {
      return request(origin, "send", { ...identity, message }, {
        keepalive: ["leave", "stop", "end"].includes(message.type),
      });
    },
    close() {
      controller.abort();
      clearTimeout(timer);
    },
  };
}

async function gatherDescription(peer, description) {
  await peer.setLocalDescription(description);
  if (peer.iceGatheringState !== "complete") {
    await new Promise((resolve, reject) => {
      function finish(error) {
        clearTimeout(timeout);
        peer.removeEventListener("icegatheringstatechange", check);
        if (error) reject(error);
        else resolve();
      }

      function check() {
        if (peer.iceGatheringState === "complete") finish();
      }

      const timeout = setTimeout(
        () => finish(new Error("WebRTC không tìm thấy địa chỉ kết nối.")),
        NEGOTIATION_TIMEOUT_MS,
      );
      peer.addEventListener("icegatheringstatechange", check);
      check();
    });
  }
  return peer.localDescription.toJSON();
}

// Gate candidates behind the local SDP, then send each one as it becomes available.
function sendIce(peer, channel, viewerId, onError) {
  let releaseCandidates;
  let enabled = true;
  let pending = new Promise((resolve) => { releaseCandidates = resolve; });

  peer.onicecandidate = ({ candidate }) => {
    if (!candidate || !enabled) return;
    pending = pending.then(() => {
      if (enabled) {
        return channel.postMessage({ type: "candidate", viewerId, candidate: candidate.toJSON() });
      }
    }).catch((error) => {
      if (enabled) onError(error);
    });
  };

  return {
    async announce(description) {
      await peer.setLocalDescription(description);
      if (!enabled) return;
      await channel.postMessage({
        type: description.type, viewerId, description, trickle: true,
      });
      releaseCandidates();
    },
    close() {
      enabled = false;
      peer.onicecandidate = null;
      releaseCandidates();
    },
  };
}

function receiveIce(peer) {
  const pending = [];
  return {
    async add(candidate) {
      if (peer.remoteDescription) await peer.addIceCandidate(candidate);
      else if (pending.length < 64) pending.push(candidate);
    },
    async describe(description) {
      await peer.setRemoteDescription(description);
      for (const candidate of pending.splice(0)) await peer.addIceCandidate(candidate);
    },
  };
}

export function publish(stream, room, onStatus) {
  const channel = channelFor(room.origin, room.hostToken, "", (error) => {
    if (!closed) onStatus("Kênh kết nối đã ngắt: " + error.message, true);
  });
  let viewer = null;
  let waitingViewer = null;
  let closed = false;

  function release(active, message) {
    if (viewer !== active) return;
    viewer = null;
    clearTimeout(active.timeout);
    active.ice?.close();
    active.peer.close();
    if (message && !closed) onStatus(message);
  }

  channel.onmessage = async ({ data }) => {
    if (!data || !isViewerId(data.viewerId)) return;
    const { type, viewerId, description, candidate } = data;
    if (type === "join") {
      if (stream) {
        await connectViewer(viewerId, data.trickle);
      } else if (waitingViewer && waitingViewer.id !== viewerId) {
        void channel.postMessage({ type: "busy", viewerId }).catch(() => {});
      } else {
        waitingViewer = { id: viewerId, trickle: data.trickle };
        onStatus("Khách đã vào phòng. Bắt đầu phát khi bạn sẵn sàng.");
      }
      return;
    }
    if (type === "leave" && waitingViewer?.id === viewerId) {
      waitingViewer = null;
      onStatus("Khách đã rời phòng.");
      return;
    }
    if (viewer?.id !== viewerId) return;
    const active = viewer;
    if (type === "leave") {
      release(active, "Máy nhận đã rời. Bạn vẫn đang phát.");
      return;
    }
    try {
      if (type === "answer" && active.peer.signalingState === "have-local-offer") {
        await active.receiver.describe(description);
      } else if (type === "candidate" && active.ice) {
        await active.receiver.add(candidate);
      }
    } catch (error) {
      release(active, "Không mở được kết nối: " + error.message);
    }
  };

  async function connectViewer(viewerId, trickle) {
    if (viewer) {
      if (viewer.id !== viewerId) {
        void channel.postMessage({ type: "busy", viewerId }).catch(() => {});
      }
      return;
    }

    const peer = new RTCPeerConnection({ iceServers: room.iceServers });
    const active = {
      id: viewerId,
      peer,
      receiver: receiveIce(peer),
      timeout: setTimeout(() => {
        release(active, "Máy nhận không kết nối được. Đang chờ kết nối lại.");
      }, NEGOTIATION_TIMEOUT_MS + 2000),
    };
    viewer = active;
    peer.onconnectionstatechange = () => {
      if (viewer !== active) return;
      if (peer.connectionState === "connected") {
        clearTimeout(active.timeout);
        onStatus("Máy nhận đã kết nối.");
      }
      if (peer.connectionState === "failed") {
        release(active, "Mất kết nối. Đang chờ máy nhận kết nối lại.");
      }
    };

    try {
      for (const track of stream.getTracks()) peer.addTrack(track, stream);
      if (trickle) {
        active.ice = sendIce(peer, channel, viewerId, (error) => {
          release(active, "Không gửi được ứng viên ICE: " + error.message);
        });
        await active.ice.announce(await peer.createOffer());
      } else {
        void gatherDescription(peer, await peer.createOffer()).then((offer) => {
          if (viewer === active) {
            return channel.postMessage({ type: "offer", viewerId, description: offer });
          }
        }).catch((error) => release(active, error.message));
      }
    } catch (error) {
      release(active, "Không gửi được lời mời kết nối: " + error.message);
    }
  }

  return {
    viewerUrl: room.viewerUrl,
    async start(media) {
      await channel.postMessage({ type: "publish" });
      if (closed) return;
      stream = media;
      const guest = waitingViewer;
      waitingViewer = null;
      if (guest) await connectViewer(guest.id, guest.trickle);
    },
    close() {
      if (closed) return;
      closed = true;
      if (viewer) {
        void channel.postMessage({ type: "stop", viewerId: viewer.id }).catch(() => {});
        release(viewer);
      }
      void channel.postMessage({ type: "end" }).catch(() => {});
      channel.close();
    },
  };
}

export function subscribe(token, { onStream, onStatus, onEnd, lowLatency = false }) {
  const viewerId = makeViewerId();
  const channel = channelFor(location.origin, token, viewerId, (error) => close(error.message), (state) => {
    if (state.waiting) onStatus("Đã vào phòng. Đang chờ máy phát chia sẻ…");
    else armTimeout();
  });
  const peer = new RTCPeerConnection({ iceServers: [] });
  const stream = new MediaStream();
  let closed = false;
  let receivedOffer = false;
  let connected = false;
  let timeout = null;
  let sender = null;
  const receiver = receiveIce(peer);

  function close(reason) {
    if (closed) return;
    closed = true;
    clearTimeout(timeout);
    void channel.postMessage({ type: "leave", viewerId }).catch(() => {});
    channel.close();
    sender?.close();
    peer.close();
    if (reason) onEnd(reason);
  }

  function armTimeout() {
    if (closed || connected || timeout !== null) return;
    timeout = setTimeout(
      () => close("Không tìm thấy máy phát. Kiểm tra tab máy phát rồi kết nối lại."),
      NEGOTIATION_TIMEOUT_MS + 2000,
    );
  }
  armTimeout();

  peer.ontrack = ({ track, receiver }) => {
    if (lowLatency && "jitterBufferTarget" in receiver) receiver.jitterBufferTarget = 0;
    stream.addTrack(track);
    onStream(stream);
  };
  peer.onconnectionstatechange = () => {
    if (closed) return;
    if (peer.connectionState === "connected") {
      connected = true;
      clearTimeout(timeout);
      onStatus("Đang nhận stream.");
    }
    if (peer.connectionState === "failed") close("Mất kết nối. Bạn có thể thử lại.");
  };

  async function onMessage({ data }) {
    if (closed || data?.viewerId !== viewerId) return;
    const { type, description, candidate } = data;
    if (type === "stop") {
      close("Máy phát đã dừng.");
    } else if (type === "busy") {
      close("Máy phát đang kết nối với một tab nhận khác.");
    } else if (type === "offer" && !receivedOffer) {
      receivedOffer = true;
      try {
        await receiver.describe(description);
        if (data.trickle) {
          sender = sendIce(peer, channel, viewerId, (error) => close(error.message));
          await sender.announce(await peer.createAnswer());
        } else {
          const answer = await gatherDescription(peer, await peer.createAnswer());
          if (!closed) await channel.postMessage({ type: "answer", viewerId, description: answer });
        }
      } catch (error) {
        close("Không mở được kết nối: " + error.message);
      }
    } else if (type === "candidate") {
      try {
        await receiver.add(candidate);
      } catch (error) {
        close("Không xử lý được ứng viên ICE: " + error.message);
      }
    }
  }

  channel.postMessage({ type: "join", viewerId, trickle: true }).then(({ iceServers, waiting }) => {
    if (closed) return;
    if (waiting) {
      clearTimeout(timeout);
      timeout = null;
      onStatus("Đã vào phòng. Đang chờ máy phát chia sẻ…");
    }
    peer.setConfiguration({ iceServers });
    channel.onmessage = onMessage;
  }).catch((error) => close(error.message));
  return { peer, close };
}
