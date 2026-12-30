"use strict";

const api = globalThis.browser ?? globalThis.chrome;
const HOST = "local.file_downloader";
// Firefox charge video.js par son manifeste.
if (globalThis.importScripts) importScripts("video.js");

// --- Liaison avec l'application ---------------------------------------------

async function send(message) {
  try {
    const reply = await api.runtime.sendNativeMessage(HOST, message);
    return reply?.ok ? { ok: true } : { ok: false, error: reply?.error ?? "Réponse vide" };
  } catch {
    return { ok: false, error: "Application introuvable : ouvrez File Downloader une fois, puis réessayez." };
  }
}

/** Cookies et en-têtes du site, pour les fichiers réservés à une session ouverte. */
async function access(url, referer, storeId, file) {
  const cookies = await api.cookies.getAll(storeId ? { url, storeId } : { url }).catch(() => []);
  return {
    cookie: cookies.map((c) => `${c.name}=${c.value}`).join("; "),
    referer: /^https?:/.test(referer ?? "") ? referer : null,
    user_agent: navigator.userAgent,
    // Pour une vidéo, le domaine de chaque cookie est nécessaire.
    cookies: file ? [] : cookies.map(({ domain, path, secure, name, value }) => ({ domain, path, secure, name, value })),
  };
}

async function download({ url, referer, storeId, ...options }) {
  if (!/^(https?|magnet):/i.test(url ?? "")) {
    return report({ ok: false, error: "Cette adresse ne peut pas être téléchargée." });
  }
  const context = /^http/i.test(url) ? await access(url, referer, storeId, options.file) : {};
  return report(await send({ action: "download", url, ...options, ...context }));
}

async function downloadVideo(tab, options, clicked) {
  if (!/^https?:/i.test(tab?.url ?? "")) return download({ url: tab?.url });
  return download({ ...(await findVideo(tab, clicked)), referer: tab.url, storeId: tab.cookieStoreId, ...options });
}

async function report(result) {
  await api.storage.local.set({ error: result.error ?? "" });
  await api.action.setBadgeBackgroundColor({ color: result.ok ? "#1d7a57" : "#b3382a" });
  await api.action.setBadgeText({ text: result.ok ? "OK" : "!" });
  if (result.ok) setTimeout(() => api.action.setBadgeText({ text: "" }), 3000);
  return result;
}

async function interceptionEnabled() {
  const { intercept } = await api.storage.local.get({ intercept: true });
  return intercept;
}

// --- Téléchargements lancés dans le navigateur --------------------------------

function canTake(item) {
  const url = item.finalUrl || item.url;
  return (
    /^https?:/i.test(url) &&
    !item.incognito &&
    !item.byExtensionId &&
    // « Enregistrer la page sous » et l'installation d'extensions restent au navigateur.
    !/^(text\/html|multipart\/related|application\/x-(chrome-extension|xpinstall))/i.test(item.mime ?? "") &&
    !/\.(crx|xpi)$/i.test(new URL(url).pathname)
  );
}

async function handOver(item) {
  if (!canTake(item) || !(await interceptionEnabled())) return false;
  const url = item.finalUrl || item.url;
  const { ok } = await download({ url, referer: item.referrer, storeId: item.cookieStoreId, file: true });
  return ok;
}

async function discard(id) {
  await api.downloads.cancel(id).catch(() => {});
  await api.downloads.erase({ id }).catch(() => {});
}

if (api.downloads.onDeterminingFilename) {
  // Chrome et dérivés : le téléchargement attend la réponse, sans demander où enregistrer.
  api.downloads.onDeterminingFilename.addListener((item, suggest) => {
    handOver(item)
      .catch(() => false)
      .then((taken) => (taken ? discard(item.id) : suggest()));
    return true;
  });
} else {
  // Firefox : pause, puis annulation si l'application a pris le relais, sinon reprise.
  api.downloads.onCreated.addListener(async (item) => {
    if (item.state !== "in_progress" || !canTake(item) || !(await interceptionEnabled())) return;
    try {
      await api.downloads.pause(item.id);
    } catch {
      return; // Déjà terminé : le fichier est dans le navigateur.
    }
    const taken = await handOver(item).catch(() => false);
    await (taken ? discard(item.id) : api.downloads.resume(item.id));
  });
}

// --- Menu du clic droit -------------------------------------------------------

// Une image, un lien ou un texte recouvre souvent la vidéo : le menu de la page reste proposé.
const ANYWHERE = ["page", "frame", "selection", "link", "image", "video", "audio"];
const MENUS = [
  { id: "link", title: "Télécharger le lien", contexts: ["link"] },
  { id: "link-mp3", title: "Télécharger le lien en MP3", contexts: ["link"] },
  { id: "image", title: "Télécharger l'image", contexts: ["image"] },
  { id: "media", title: "Télécharger ce média", contexts: ["video", "audio"] },
  { id: "page", title: "Télécharger la vidéo de cette page", contexts: ANYWHERE },
  { id: "page-mp3", title: "Télécharger cette page en MP3", contexts: ANYWHERE },
];

api.runtime.onInstalled.addListener(async () => {
  await api.contextMenus.removeAll();
  for (const menu of MENUS) api.contextMenus.create(menu);
});

api.contextMenus.onClicked.addListener((info, tab) => {
  const mp3 = info.menuItemId.endsWith("-mp3");
  const target = info.menuItemId.replace("-mp3", "");
  if (target === "page" || target === "media") {
    downloadVideo(tab, { mp3 }, info.srcUrl);
    return;
  }
  const url = target === "link" ? info.linkUrl : info.srcUrl;
  download({ url, referer: info.frameUrl || info.pageUrl || tab?.url, storeId: tab?.cookieStoreId, mp3 });
});

// --- Messages de la fenêtre et des liens magnet ---------------------------------

api.runtime.onMessage.addListener((message, sender, reply) => {
  if (sender.id !== api.runtime.id) return false;
  if (message.type === "ping") {
    send({ action: "ping" }).then(reply);
  } else if (message.type === "magnet" && /^magnet:/i.test(message.url)) {
    download({ url: message.url }).then(reply);
  } else if (message.type === "download" && !sender.tab) {
    const { tabId, mp3, quality } = message;
    api.tabs.get(tabId).then((tab) => downloadVideo(tab, { mp3, quality })).then(reply);
  } else {
    return false;
  }
  return true;
});
