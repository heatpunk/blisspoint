import { describe, it, expect, vi } from "vitest";

// Regression test for the boot race that made the password prompt reappear on
// every startup. Zustand's `persist` middleware writes to the server on every
// state change — including the ones that fire before hydration completes. Before
// hydration the store holds the seed (empty) miner list, and POSTing that to
// /api/state made the server drop the saved passwords for every miner, so the
// prompt came back on every boot.
//
// The fix gates all persistence (localStorage + /api/state) until the server's
// state has been read during hydration. These tests prove the client no longer
// writes state to the server before hydration, and that the real state is still
// persisted after hydration (the gate must not block legitimate writes).
//
// Note: the client posts zustand's storage envelope, { state: {...}, version: N };
// the server normalizes both the envelope and the bare shape via unwrapState().

type Call = { url: string; method?: string; body?: string };

// The shape the server returns for GET /api/state: miners present, passwords
// masked with the __stored__ placeholder (the browser never holds the real one).
const serverState = {
  miners: [
    {
      id: "m1",
      ip: "192.168.1.50",
      model: "S19",
      config: { name: "Soffan", powerMin: 0, powerMax: 0, powerTarget: 0, apiPassword: "__stored__" },
    },
  ],
  selectedId: "m1",
  theme: "dark",
};

async function importFreshStore(calls: Call[]) {
  let resolveGet: () => void = () => {};
  const fetchMock = vi.fn((url: unknown, init?: RequestInit) => {
    const u = String(url);
    calls.push({ url: u, method: init?.method, body: init?.body as string | undefined });
    if (u === "/api/state" && (!init || !init.method)) {
      // GET /api/state: defer the response so we can fire pre-hydration state
      // changes (the mount-time pollLive / 1s tick) before it resolves.
      return new Promise<{ ok: boolean; json: () => Promise<unknown> }>((resolve) => {
        resolveGet = () => resolve({ ok: true, json: () => Promise.resolve(serverState) });
      });
    }
    if (u === "/api/state") {
      return Promise.resolve({ ok: true });
    }
    return Promise.resolve({ ok: true, json: () => Promise.resolve({ ok: true, needPassword: false }) });
  });
  (globalThis as { fetch?: unknown }).fetch = fetchMock;
  vi.resetModules();
  const { useMiners } = await import("@/store/miners");
  return { useMiners, resolveGet };
}

const postsOf = (calls: Call[]) => calls.filter((c) => c.url === "/api/state" && c.method === "POST");

const minersOf = (body: string) => {
  const parsed = JSON.parse(body);
  // Unwrap the zustand storage envelope { state, version } when present.
  return Array.isArray(parsed.state?.miners) ? parsed.state.miners : Array.isArray(parsed.miners) ? parsed.miners : null;
};

describe("boot race — state persistence before hydration (password wipe)", () => {
  it("does not write state to the server before hydration completes", async () => {
    const calls: Call[] = [];
    const { useMiners, resolveGet } = await importFreshStore(calls);

    // Mount-time state changes fire before the server read resolves. This is
    // exactly what Index.tsx does on mount and on the 1s tick interval.
    useMiners.setState({ liveMode: true });
    useMiners.setState({ scanning: true });
    await Promise.resolve();

    // The boot race: these pre-hydration writes used to POST the empty seed miner
    // list, which made the server drop the saved passwords. They must not reach
    // the server at all.
    expect(postsOf(calls).length).toBe(0);

    // Complete the server read — hydration finishes via the raw set (no POST).
    resolveGet();
    await new Promise((r) => setTimeout(r, 50));
  });

  it("persists the real state to the server after hydration (the gate must not block writes)", async () => {
    const calls: Call[] = [];
    const { useMiners, resolveGet } = await importFreshStore(calls);

    resolveGet();
    await new Promise((r) => setTimeout(r, 50));

    // After hydration, a user action must persist to the server.
    useMiners.setState({ liveMode: true });
    await new Promise((r) => setTimeout(r, 50));

    const posts = postsOf(calls);
    expect(posts.length).toBeGreaterThan(0);
    const last = posts[posts.length - 1];
    expect(last.body).toBeTruthy();
    const miners = minersOf(last.body as string);
    expect(Array.isArray(miners)).toBe(true);
    expect(miners.length).toBe(1);
    expect(miners[0].ip).toBe("192.168.1.50");
    expect(miners[0].config.apiPassword).toBe("__stored__");
  });
});
