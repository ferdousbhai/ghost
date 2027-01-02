/**
 * Keeps the app shell, and nothing else, so SummonGhost opens without a
 * connection. Network first with a 3 s race to the cached shell: an online
 * visit gets the deployed files and refreshes the copy, while a hung mobile
 * link opens from cache while the network still updates it in the background.
 * Requests to machines are never touched.
 */
const CACHE = "summonghost-shell";
const SHELL_WAIT = 3000;
const SHELL = [
  "/", "/app.css", "/js/app.js", "/js/account.js", "/js/net.js", "/js/store.js", "/js/push.js", "/js/markdown.js", "/js/thread.js", "/js/tool-call.js",
  "/manifest.webmanifest", "/icons/ghost.svg", "/icons/icon-192.png", "/icons/icon-512.png",
];

async function fetchShell(request, key, waitUntil, waitMs = SHELL_WAIT) {
  let cacheWrite = Promise.resolve();
  const network = fetch(request).then((response) => {
    if (response.ok) {
      const copy = response.clone();
      cacheWrite = caches.open(CACHE).then((cache) => cache.put(key, copy)).catch(() => {});
    }
    return response;
  });
  // Register synchronously during the fetch event so slow network responses still refresh the cache.
  waitUntil(network.then(() => cacheWrite, () => {}));
  const cached = () => caches.open(CACHE).then((cache) => cache.match(key)).catch(() => undefined);
  let timer = 0;
  const waited = new Promise((resolve) => {
    timer = setTimeout(() => resolve("waited"), waitMs);
  });
  try {
    const first = await Promise.race([network, waited]);
    clearTimeout(timer);
    if (first !== "waited") return first;
    // Slow network: serve the cached shell if present; if uncached, keep awaiting the network.
    const hit = await cached();
    if (hit) return hit;
    try {
      return await network;
    } catch {
      return Response.error();
    }
  } catch {
    clearTimeout(timer);
    return (await cached()) || Response.error();
  }
}

self.addEventListener("install", (event) => {
  event.waitUntil(caches.open(CACHE).then((cache) => cache.addAll(SHELL)).then(() => self.skipWaiting()));
});
self.addEventListener("activate", (event) => event.waitUntil(self.clients.claim()));

self.addEventListener("fetch", (event) => {
  const url = new URL(event.request.url);
  if (event.request.method !== "GET" || url.origin !== self.location.origin) return;
  const key = url.pathname;
  if (!SHELL.includes(key)) return;
  event.respondWith(fetchShell(event.request, key, (p) => event.waitUntil(p)));
});

const TAILNET_HOST = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)+\.ts\.net(?::\d{1,5})?$/;

/**
 * An alert as it is shown:
 * - Immediate For you interrupts (`kind === "for-you-immediate"`, e.g. courier
 *   at the door or meeting in 10 minutes) open `/#for-you` with
 *   `tag: "for-you-immediate:<id>"`, `renotify: true`, `requireInteraction: true`.
 * - Turn-completion alerts (`{ title, body, url }`) restrict their link strictly
 *   to `/` or `/#/<tailnet-host>` on this origin (never `#add=` or arbitrary paths)
 *   and tag by machine so newer alerts replace older ones from the same machine.
 */
function shown(alert, origin) {
  if (alert?.kind === "for-you-immediate") {
    const rawFrom = typeof alert.from === "string" ? alert.from.trim() : "";
    const rawTitle = typeof alert.title === "string" ? alert.title.trim() : "";
    const rawSource = typeof alert.source === "string" ? alert.source.trim() : "";
    let title = "For you";
    if (rawFrom && rawTitle && !rawTitle.toLowerCase().startsWith(rawFrom.toLowerCase())) {
      title = `${rawFrom} · ${rawTitle}`;
    } else if (rawTitle) {
      title = rawTitle;
    } else if (rawFrom) {
      title = rawFrom;
    } else if (rawSource) {
      title = `For you · ${rawSource}`;
    }
    const body = String(alert.body ?? alert.line ?? "").trim();
    const id = typeof alert.id === "string" ? alert.id.trim() : "";
    return {
      title,
      body,
      url: origin + "/#for-you",
      tag: "for-you-immediate:" + id,
      renotify: true,
      requireInteraction: true,
    };
  }
  let host = "";
  let url = origin + "/";
  if (typeof alert?.url === "string") {
    try {
      const parsed = new URL(alert.url);
      if (parsed.origin === origin && parsed.pathname === "/" && !parsed.search && parsed.hash.startsWith("#/")) {
        const raw = decodeURIComponent(parsed.hash.slice(2)).toLowerCase();
        const [name, port] = raw.split(":");
        const portOk = !port || (Number(port) >= 1 && Number(port) <= 65535);
        if (TAILNET_HOST.test(raw) && name.split(".").length >= 4 && portOk) {
          host = raw;
          url = origin + "/#/" + encodeURIComponent(host);
        }
      }
    } catch {}
  }
  return { title: String(alert?.title || "Ghost"), body: String(alert?.body || ""), url, tag: host ? "ghost:" + host : "ghost" };
}

function samePage(a, b) {
  try {
    const ua = new URL(a, self.location.origin), ub = new URL(b, self.location.origin);
    return ua.origin === ub.origin && ua.pathname === ub.pathname && decodeURIComponent(ua.hash) === decodeURIComponent(ub.hash);
  } catch {
    return a === b;
  }
}

// A ghost finished a turn, or For you raised an immediate time-critical interrupt.
self.addEventListener("push", (event) => {
  let alert = {};
  try { alert = event.data.json(); } catch {}
  const { title, body, url, tag, renotify, requireInteraction } = shown(alert, self.location.origin);
  const immediate = alert?.kind === "for-you-immediate";
  event.waitUntil(self.clients.matchAll({ type: "window", includeUncontrolled: true }).then((open) => {
    if (!immediate && open.some((client) => client.focused && samePage(client.url, url))) return;
    const opts = { body, tag, icon: "/icons/icon-192.png", badge: "/icons/icon-192.png", data: { url } };
    if (renotify) opts.renotify = true;
    if (requireInteraction) opts.requireInteraction = true;
    return self.registration.showNotification(title, opts);
  }));
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  const url = event.notification.data?.url || "/";
  event.waitUntil(self.clients.matchAll({ type: "window", includeUncontrolled: true }).then((open) => {
    const exact = open.find((client) => samePage(client.url, url));
    if (exact) return exact.focus();
    const app = open.find((client) => {
      const u = new URL(client.url);
      return u.origin === self.location.origin && u.pathname === "/";
    });
    return app ? app.navigate(url).then((client) => (client || app).focus(), () => self.clients.openWindow(url)) : self.clients.openWindow(url);
  }));
});
