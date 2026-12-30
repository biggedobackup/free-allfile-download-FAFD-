"use strict";

// Un clic sur un lien magnet l'envoie à File Downloader.
(() => {
  const api = globalThis.browser ?? globalThis.chrome;
  let enabled = true;
  api.storage.local.get({ intercept: true }).then((saved) => (enabled = saved.intercept));
  api.storage.onChanged.addListener((changes) => {
    if (changes.intercept) enabled = changes.intercept.newValue;
  });

  document.addEventListener(
    "click",
    async (event) => {
      // isTrusted : une page ne peut pas simuler le clic de l'utilisateur.
      if (!enabled || !event.isTrusted || event.button !== 0) return;
      const link = event.composedPath().find((node) => node instanceof HTMLAnchorElement);
      if (!link || !/^magnet:/i.test(link.href)) return;
      event.preventDefault();
      const url = link.href;
      const result = await api.runtime.sendMessage({ type: "magnet", url }).catch(() => null);
      if (!result?.ok) location.href = url;
    },
    true,
  );
})();
