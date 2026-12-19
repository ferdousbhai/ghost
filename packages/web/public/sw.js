/**
 * Keeps the app shell, and nothing else, so SummonGhost opens without a
 * connection. Network first: an online visit always gets the deployed files
 * and refreshes the copy. Requests to machines are never touched.
 */
const CACHE = "summonghost-shell";
const SHELL = [
  "/", "/app.css", "/js/app.js", "/js/account.js", "/js/net.js", "/js/store.js", "/js/push.js", "/js/markdown.js", "/js/thread.js", "/js/tool-call.js",
  "/manifest.webmanifest", "/icons/ghost.svg", "/icons/icon-192.png", "/icons/icon-512.png",
];

self.addEventListener("install", (event) => {
  event.waitUntil(caches.open(CACHE).then((cache) => cache.addAll(SHELL)).then(() => self.skipWaiting()));
});
self.addEventListener("activate", (event) => event.waitUntil(self.clients.claim()));

self.addEventListener("fetch", (event) => {
  const url = new URL(event.request.url);
  if (event.request.method !== "GET" || url.origin !== self.location.origin) return;
  const key = url.pathname;
  if (!SHELL.includes(key)) return;
  event.respondWith(
    fetch(event.request)
      .then((response) => {
        if (response.ok) {
          const copy = response.clone();
          event.waitUntil(caches.open(CACHE).then((cache) => cache.put(key, copy)).catch(() => {}));
        }
        return response;
      })
      .catch(() => caches.match(key).then((hit) => hit || Response.error())),
  );
});

const TAILNET_HOST = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)+\.ts\.net(?::\d{1,5})?$/;

/**
 * An alert as it is shown: `{ title, body, url }` from one of the owner's
 * machines, its link restricted strictly to `/` or `/#/<tailnet-host>` on this
 * origin (never `#add=` or arbitrary paths). The tag is the machine the link
 * names, so a machine's newer alert replaces its own older one.
 */
function shown(alert, origin) {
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

// A ghost finished a turn. The chat the owner is looking at needs no alert.
self.addEventListener("push", (event) => {
  let alert = {};
  try { alert = event.data.json(); } catch {}
  const { title, body, url, tag } = shown(alert, self.location.origin);
  event.waitUntil(self.clients.matchAll({ type: "window", includeUncontrolled: true }).then((open) => {
    if (open.some((client) => client.focused && samePage(client.url, url))) return;
    return self.registration.showNotification(title, { body, tag, icon: "/icons/icon-192.png", badge: "/icons/icon-192.png", data: { url } });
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
