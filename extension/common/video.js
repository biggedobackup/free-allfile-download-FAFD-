"use strict";

// --- Trouver la vidéo regardée ------------------------------------------------

/**
 * Exécutée dans la page.
 * Renvoie l'adresse propre de la vidéo la plus visible, et celle de son fichier s'il est direct.
 * Dans un fil d'actualité, l'adresse de la page ne désigne aucune vidéo.
 */
function locateVideo() {
  const rules = [
    [/(^|\.)facebook\.com$/, /^\/(reel\/\d|watch\/?\?(.*&)?v=\d|[^/]+\/videos\/|video\.php\?|share\/[vr]\/|groups\/[^/]+\/(permalink|posts)\/\d|[^/]+\/posts\/|(permalink|story)\.php\?)/],
    [/(^|\.)instagram\.com$/, /^\/([^/]+\/)?(p|tv|reels?)\/(?!audio\/)[\w-]+/],
    [/(^|\.)tiktok\.com$/, /^\/@[^/]*\/video\/\d+/],
    [/(^|\.)(x|twitter)\.com$/, /^\/[^/]+\/status\/\d+/],
    [/(^|\.)reddit\.com$/, /^\/(r|user)\/[^/]+\/comments\/\w+/],
  ];
  const rule = rules.find(([host]) => host.test(location.hostname))?.[1];
  const matches = (url) => url.origin === location.origin && rule.test(url.pathname + url.search);

  const visibleArea = (video) => {
    const r = video.getBoundingClientRect();
    const width = Math.min(r.right, innerWidth) - Math.max(r.left, 0);
    const height = Math.min(r.bottom, innerHeight) - Math.max(r.top, 0);
    return width > 0 && height > 0 ? width * height : 0;
  };
  // Une vidéo en lecture passe avant une vidéo en pause, même plus grande.
  const score = (video) => visibleArea(video) * (video.paused ? 1 : 100);
  const video = [...document.querySelectorAll("video")]
    .filter((v) => visibleArea(v) > 10000)
    .sort((a, b) => score(b) - score(a))[0];
  const file = /^https?:/i.test(video?.currentSrc ?? "") ? video.currentSrc : null;

  if (rule && matches(new URL(location.href))) return { url: location.href, file };
  if (!rule || !video) return { url: null, file };

  // Facebook inscrit le numéro de la vidéo autour de son lecteur.
  const id = video.closest("[data-video-id]")?.dataset.videoId;
  if (location.hostname.endsWith("facebook.com") && /^\d+$/.test(id ?? "")) {
    return { url: `${location.origin}/watch/?v=${id}`, file };
  }
  for (let node = video; node && !node.matches("body, main, [role=feed], [role=main]"); node = node.parentElement) {
    const tiktok = /^xgwrapper-\d+-(\d+)$/.exec(node.id)?.[1];
    if (tiktok) return { url: `${location.origin}/@_/video/${tiktok}`, file };
    const link = [...node.querySelectorAll("a[href]")].find((a) => URL.canParse(a.href) && matches(new URL(a.href)));
    if (link) return { url: link.href, file };
  }
  return { url: null, file };
}

/**
 * Adresse à télécharger pour cet onglet, avec les flux à essayer si la page ne donne rien.
 * `clicked` : fichier de la vidéo sur laquelle on a fait un clic droit.
 */
async function findVideo(tab, clicked) {
  const [injection] = await api.scripting
    .executeScript({ target: { tabId: tab.id }, func: locateVideo })
    .catch(() => []);
  const { url, file } = injection?.result ?? {};
  const streams = await streamsOf(tab);
  const direct = /^https?:/i.test(clicked ?? "") ? clicked : null;
  return {
    url: url ?? direct ?? tab.url,
    media: [file, ...streams].filter((m) => /^https?:/i.test(m ?? "")).slice(0, 4),
    title: tab.title,
  };
}

// --- Flux vidéo demandés par les pages ------------------------------------------

// Une seule écriture à la fois : les demandes arrivent en rafale.
let writing = Promise.resolve();

async function remember({ tabId, url }) {
  if (tabId < 0) return;
  const tab = await api.tabs.get(tabId).catch(() => null);
  if (!tab?.url || tab.incognito) return;
  const key = `streams-${tabId}`;
  const saved = (await api.storage.session.get(key))[key];
  const urls = saved?.page === tab.url ? saved.urls : [];
  // Le premier flux est le principal, les suivants n'en sont que des qualités.
  if (urls.length >= 3 || urls.includes(url)) return;
  await api.storage.session.set({ [key]: { page: tab.url, urls: [...urls, url] } });
}

async function streamsOf(tab) {
  const key = `streams-${tab.id}`;
  const saved = (await api.storage.session.get(key))[key];
  return saved?.page === tab.url ? saved.urls : [];
}

api.webRequest.onBeforeRequest.addListener(
  (request) => {
    writing = writing.then(() => remember(request)).catch(() => {});
  },
  { urls: ["*://*/*.m3u8*", "*://*/*.mpd*"] },
);
api.tabs.onRemoved.addListener((tabId) => api.storage.session.remove(`streams-${tabId}`));
