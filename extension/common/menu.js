"use strict";

// TikTok, YouTube et d'autres remplacent le menu du clic droit sur leurs vidéos : celui du
// navigateur, avec File Downloader, n'apparaît plus. Le premier clic droit sur une vidéo le
// rétablit ; un second clic droit juste après laisse passer le menu du site.
(() => {
  const SECOND_CLICK = 3000;
  let last = -Infinity;

  // Sur window et dès le début du chargement : passe avant les écouteurs du site.
  window.addEventListener(
    "contextmenu",
    (event) => {
      const onVideo = document
        .elementsFromPoint(event.clientX, event.clientY)
        .some((element) => element instanceof HTMLVideoElement);
      if (!event.isTrusted || !onVideo) return;
      const second = event.timeStamp - last < SECOND_CLICK;
      last = second ? -Infinity : event.timeStamp;
      if (!second) event.stopImmediatePropagation();
    },
    true,
  );
})();
