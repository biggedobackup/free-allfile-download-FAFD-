"use strict";

const api = globalThis.browser ?? globalThis.chrome;
const $ = (id) => document.getElementById(id);
const SITES = { origins: ["<all_urls>"] };

function show(text, isError = false) {
  $("status").textContent = text;
  $("status").classList.toggle("error", isError);
}

async function start() {
  const [tab] = await api.tabs.query({ active: true, currentWindow: true });
  const saved = await api.storage.local.get({ intercept: true, quality: "1080", error: "" });
  const downloadable = /^https?:/i.test(tab?.url ?? "");

  $("title").textContent = downloadable ? tab.title || tab.url : "Aucune page à télécharger ici";
  $("download").disabled = $("mp3").disabled = !downloadable;
  $("intercept").checked = saved.intercept;
  document.querySelector(`[name=quality][value="${saved.quality}"]`).checked = true;

  $("intercept").addEventListener("change", (e) => api.storage.local.set({ intercept: e.target.checked }));
  $("quality").addEventListener("change", (e) => api.storage.local.set({ quality: e.target.value }));
  $("download").addEventListener("click", () => download(tab, false));
  $("mp3").addEventListener("click", () => download(tab, true));
  $("grant").addEventListener("click", async () => {
    $("grant").hidden = await api.permissions.request(SITES);
  });

  // Firefox laisse l'utilisateur refuser cet accès, nécessaire aux cookies et aux liens magnet.
  $("grant").hidden = await api.permissions.contains(SITES);

  if (saved.error) {
    show(saved.error, true);
    await api.storage.local.set({ error: "" });
    await api.action.setBadgeText({ text: "" });
  } else {
    const { ok, error } = await api.runtime.sendMessage({ type: "ping" });
    if (!ok) show(error, true);
  }
}

async function download(tab, mp3) {
  $("download").disabled = $("mp3").disabled = true;
  show("Envoi à File Downloader…");
  const quality = Number(document.querySelector("[name=quality]:checked").value) || null;
  const message = { type: "download", tabId: tab.id, mp3, quality };
  const { ok, error } = await api.runtime.sendMessage(message);
  show(ok ? "Ajouté dans File Downloader." : error, !ok);
  if (ok) await api.storage.local.set({ error: "" });
  $("download").disabled = $("mp3").disabled = false;
}

start();
