import { getUsageStats, statsEmitter, getActiveRequests } from "../../../lib/usageDb.js";

export const dynamic = "force-dynamic";

const BROADCAST_DEBOUNCE_MS = 1000;

// One shared broadcaster per period: heavy getUsageStats() work is done once
// per debounce window and fanned out to every subscriber, instead of once per
// client per stats event.
const channels = new Map();

function getChannel(period) {
  let channel = channels.get(period);
  if (!channel) {
    channel = { clients: new Set(), timer: null, stats: null };
    channels.set(period, channel);
  }
  return channel;
}

async function broadcast(period) {
  const channel = channels.get(period);
  if (!channel) return;
  channel.timer = null;
  if (channel.clients.size === 0) {
    channels.delete(period);
    return;
  }
  try {
    const [stats, live] = await Promise.all([getUsageStats(period), getActiveRequests()]);
    channel.stats = stats;
    const payload = JSON.stringify({ ...stats, ...live });
    for (const client of [...channel.clients]) {
      if (!client.push(payload)) channel.clients.delete(client);
    }
  } catch (error) {
    console.error("[usage-stream] stats broadcast failed:", error?.message || error);
  }
}

function scheduleBroadcast(period) {
  const channel = getChannel(period);
  if (channel.timer) return;
  channel.timer = setTimeout(() => { void broadcast(period); }, BROADCAST_DEBOUNCE_MS);
  channel.timer.unref?.();
}

// Lightweight: only refresh the live fields against the last full stats.
async function broadcastPending(period) {
  const channel = channels.get(period);
  if (!channel || !channel.stats || channel.clients.size === 0) return;
  try {
    const live = await getActiveRequests();
    const payload = JSON.stringify({ ...channel.stats, ...live });
    for (const client of [...channel.clients]) {
      if (!client.push(payload)) channel.clients.delete(client);
    }
  } catch {
    /* next event will retry */
  }
}

statsEmitter.on("update", () => {
  for (const period of channels.keys()) scheduleBroadcast(period);
});
statsEmitter.on("pending", () => {
  for (const period of channels.keys()) void broadcastPending(period);
});

export async function GET(req, res) {
  const encoder = new TextEncoder();
  const { searchParams } = new URL("http://localhost" + req.originalUrl);
  const period = searchParams.get("period") || "today";
  const channel = getChannel(period);
  const state = { closed: false, keepalive: null, controller: null };

  const client = {
    push(payload) {
      if (state.closed) return false;
      try {
        state.controller.enqueue(encoder.encode(`data: ${payload}\n\n`));
        return true;
      } catch {
        state.closed = true;
        cleanup();
        return false;
      }
    },
  };

  let cleanup = () => {};
  const stream = new ReadableStream({
    async start(controller) {
      state.controller = controller;
      cleanup = () => {
        state.closed = true;
        channel.clients.delete(client);
        if (channel.clients.size === 0) {
          if (channel.timer) clearTimeout(channel.timer);
          channel.timer = null;
          channels.delete(period);
        }
        if (state.keepalive) clearInterval(state.keepalive);
        state.keepalive = null;
      };

      // Initial snapshot for this subscriber (full stats are shared after that).
      try {
        const stats = await getUsageStats(period);
        channel.stats = stats;
        client.push(JSON.stringify(stats));
      } catch (error) {
        console.error("[usage-stream] initial stats failed:", error?.message || error);
      }

      channel.clients.add(client);
      req.on?.("close", cleanup);

      state.keepalive = setInterval(() => {
        if (state.closed) { cleanup(); return; }
        try {
          controller.enqueue(encoder.encode(": ping\n\n"));
        } catch {
          cleanup();
        }
      }, 25000);
    },

    cancel() {
      cleanup();
    },
  });

  return new Response(stream, {
    headers: {
      "Content-Type": "text/event-stream",
      "Cache-Control": "no-cache",
      Connection: "keep-alive",
    },
  });
}
