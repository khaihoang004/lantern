import { DurableObject } from "cloudflare:workers";

const TTL_MS = 15 * 60 * 1000;
const LOCKOUT_MS = 5 * 60 * 1000;
const MAX_FAILS = 5;

function json(data, status = 200) {
  return new Response(JSON.stringify(data), {
    status,
    headers: {
      "Content-Type": "application/json; charset=utf-8",
      "Access-Control-Allow-Origin": "*",
      "Access-Control-Allow-Methods": "GET, POST, OPTIONS",
      "Access-Control-Allow-Headers": "Content-Type",
    },
  });
}

async function sha256Hex(text) {
  const buf = new TextEncoder().encode(text);
  const hash = await crypto.subtle.digest("SHA-256", buf);
  return Array.from(new Uint8Array(hash), (b) => b.toString(16).padStart(2, "0")).join("");
}

function randomHex(bytes = 16) {
  const arr = new Uint8Array(bytes);
  crypto.getRandomValues(arr);
  return Array.from(arr, (b) => b.toString(16).padStart(2, "0")).join("");
}

function randomNineDigitCode() {
  const arr = new Uint32Array(1);
  crypto.getRandomValues(arr);
  return String((arr[0] % 900_000_000) + 100_000_000);
}

export class RoomCoordinator extends DurableObject {
  async fetch(request) {
    const url = new URL(request.url);
    const now = Date.now();

    if (request.method === "POST" && url.pathname === "/v1/register") {
      const body = await request.json();
      const existing = await this.ctx.storage.get("ticket");
      if (existing && now - existing.updatedAtMs < TTL_MS) {
        if (!body.host_secret || existing.hostSecret !== body.host_secret) {
          return json({ error: "host_secret mismatch for active room" }, 403);
        }
      }
      const code = url.searchParams.get("code") || body.device_code;
      const hostSecret = existing?.hostSecret || body.host_secret || randomHex(16);
      const pinHash = await sha256Hex(`${code}:${body.access_pin || ""}`);
      const ticket = {
        deviceCode: code,
        hostSecret,
        deviceName: body.device_name || "Lantern Host",
        httpPort: body.http_port || 47989,
        httpsPort: body.https_port || 47984,
        candidates: body.candidates || [],
        vpnIps: body.vpn_ips || [],
        pinHash,
        updatedAtMs: now,
      };
      await this.ctx.storage.put("ticket", ticket);
      await this.ctx.storage.setAlarm(now + TTL_MS);
      return json({
        device_code: code,
        host_secret: hostSecret,
        expires_in_secs: Math.floor(TTL_MS / 1000),
      });
    }

    const ticket = await this.ctx.storage.get("ticket");
    if (!ticket || now - ticket.updatedAtMs > TTL_MS) {
      return json({ error: "Device code expired or not found" }, 404);
    }

    if (request.headers.get("Upgrade") === "websocket" && url.pathname.startsWith("/v1/ws/")) {
      const role = url.searchParams.get("role") || "client";
      if (role === "host") {
        const secret = url.searchParams.get("secret") || "";
        if (!secret || secret !== ticket.hostSecret) {
          return json({ error: "Invalid host secret" }, 403);
        }
        for (const existingHost of this.ctx.getWebSockets("host")) {
          try {
            existingHost.close(1000, "Replaced");
          } catch {}
        }
        const pair = new WebSocketPair();
        const [client, server] = Object.values(pair);
        this.ctx.acceptWebSocket(server, ["host"]);
        return new Response(null, { status: 101, webSocket: client });
      }
    }

    const clientIp = request.headers.get("CF-Connecting-IP") || "unknown";
    const failKey = `fail:${clientIp}`;
    const failState = (await this.ctx.storage.get(failKey)) || { count: 0, lockedUntilMs: 0 };
    if (failState.lockedUntilMs > now) {
      return json({ error: "Too many wrong PIN attempts; temporarily locked" }, 429);
    }

    const pinAttempt = url.searchParams.get("pin") ?? (request.method === "POST" ? (await request.clone().json()).access_pin : "");
    const attemptHash = await sha256Hex(`${ticket.deviceCode}:${pinAttempt || ""}`);
    if (attemptHash !== ticket.pinHash) {
      const nextCount = failState.count + 1;
      await this.ctx.storage.put(failKey, {
        count: nextCount,
        lockedUntilMs: nextCount >= MAX_FAILS ? now + LOCKOUT_MS : 0,
      });
      return json({ error: "Invalid PIN" }, 401);
    }
    await this.ctx.storage.delete(failKey);

    if (request.headers.get("Upgrade") === "websocket" && url.pathname.startsWith("/v1/ws/")) {
      const cid = randomHex(6);
      const pair = new WebSocketPair();
      const [client, server] = Object.values(pair);
      // Use Cloudflare WebSocket Hibernation API with authenticated role tags
      this.ctx.acceptWebSocket(server, ["client", cid]);
      const notice = JSON.stringify({ type: "client_connected", clientId: cid });
      for (const h of this.ctx.getWebSockets("host")) {
        try {
          h.send(notice);
        } catch {}
      }
      return new Response(null, { status: 101, webSocket: client });
    }

    if (request.method === "POST" && url.pathname === "/v1/resolve") {
      return json({
        device_name: ticket.deviceName,
        http_port: ticket.httpPort,
        https_port: ticket.httpsPort,
        candidates: ticket.candidates,
        vpn_ips: ticket.vpnIps,
      });
    }

    if (request.method === "POST" && url.pathname === "/v1/punch") {
      const body = await request.json();
      const offers = (await this.ctx.storage.get("offers")) || [];
      const tokenHex = randomHex(16);
      const offer = {
        from_role: body.from_role || "client",
        candidates: body.candidates || [],
        session_token_hex: tokenHex,
        created_at_ms: now,
      };
      offers.push(offer);
      const recent = offers.slice(-16);
      await this.ctx.storage.put("offers", recent);
      for (const ws of this.ctx.getWebSockets()) {
        try {
          ws.send(JSON.stringify({ type: "punch_offer", offer }));
        } catch {}
      }
      return json({ ok: true, offers: recent, session_token_hex: tokenHex });
    }

    if (request.method === "GET" && url.pathname.startsWith("/v1/punch/")) {
      const offers = (await this.ctx.storage.get("offers")) || [];
      return json({ offers });
    }

    return json({ error: "Not found" }, 404);
  }

  async webSocketMessage(ws, message) {
    const tags = this.ctx.getTags(ws);
    const targets = tags.includes("host")
      ? this.ctx.getWebSockets("client")
      : this.ctx.getWebSockets("host");
    for (const peer of targets) {
      try {
        peer.send(message);
      } catch {}
    }
  }

  async webSocketClose(ws) {
    const tags = this.ctx.getTags(ws);
    if (tags.includes("host")) {
      for (const c of this.ctx.getWebSockets("client")) {
        try {
          c.close(1011, "Host disconnected");
        } catch {}
      }
    } else {
      const notice = JSON.stringify({ type: "client_disconnected", clientId: tags[1] || "" });
      for (const h of this.ctx.getWebSockets("host")) {
        try {
          h.send(notice);
        } catch {}
      }
    }
  }

  async webSocketError(ws) {
    await this.webSocketClose(ws);
  }

  async alarm() {
    await this.ctx.storage.deleteAll();
  }
}

export default {
  async fetch(request, env) {
    if (request.method === "OPTIONS") {
      return json({}, 204);
    }
    const url = new URL(request.url);
    if (url.pathname === "/healthz") {
      return json({ ok: true, service: "lantern-coord-edge" });
    }

    let code = null;
    if (url.pathname.startsWith("/v1/punch/")) {
      code = url.pathname.slice("/v1/punch/".length).split("/")[0];
    } else if (url.pathname.startsWith("/v1/ws/")) {
      code = url.pathname.slice("/v1/ws/".length).split("/")[0];
    } else if (request.method === "POST" && (url.pathname === "/v1/register" || url.pathname === "/v1/resolve" || url.pathname === "/v1/punch")) {
      const clone = request.clone();
      const body = await clone.json().catch(() => ({}));
      code = body.device_code || (url.pathname === "/v1/register" ? randomNineDigitCode() : null);
      if (url.pathname === "/v1/register" && code) {
        url.searchParams.set("code", code);
      }
    }

    if (!code || !/^\d{9}$/.test(code)) {
      return json({ error: "Valid 9-digit device_code required" }, 400);
    }
    const id = env.ROOMS.idFromName(code);
    const stub = env.ROOMS.get(id);
    return stub.fetch(new Request(url.toString(), request));
  },
};
