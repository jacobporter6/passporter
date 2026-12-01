// Loads the WASM app. An external module because the CSP forbids inline
// scripts; trunk's preload links (see Trunk.toml) carry the hashed URLs.
// Keep bottom controls above keyboards that resize only the visual viewport.
const viewport = window.visualViewport;
if (viewport) {
  const root = document.documentElement;
  let scheduled = false;
  let revealField = false;
  const updateViewport = () => {
    scheduled = false;
    const reveal = revealField;
    revealField = false;
    const visibleBottom = viewport.offsetTop + viewport.height;
    // Pinch zoom also shrinks the visual viewport.
    const inset = viewport.scale === 1
      ? Math.max(0, root.clientHeight - visibleBottom)
      : 0;
    root.style.setProperty("--viewport-bottom-inset", `${inset}px`);
    if (inset > 0) {
      root.style.setProperty("--visible-height", `${viewport.height}px`);
    } else {
      root.style.removeProperty("--visible-height");
    }

    const field = document.activeElement;
    // The keyboard can open after the browser's initial focus scroll.
    if (!reveal || viewport.scale !== 1 ||
        !field?.matches("textarea, input[type=text], input[type=password]")) return;

    const bottom = field.getBoundingClientRect().bottom;
    const sheet = field.closest(".sheet");
    if (sheet) {
      const sheetBottom = Math.min(visibleBottom, sheet.getBoundingClientRect().bottom);
      if (bottom > sheetBottom) {
        sheet.scrollTop += Math.ceil(bottom - sheetBottom);
      }
    } else if (inset > 0 && bottom > visibleBottom) {
      field.scrollIntoView({ block: "nearest", inline: "nearest" });
    }
  };
  const scheduleUpdate = () => {
    if (!scheduled) {
      scheduled = true;
      queueMicrotask(updateViewport);
    }
  };
  const scheduleReveal = () => {
    revealField = true;
    scheduleUpdate();
  };
  viewport.addEventListener("resize", scheduleReveal);
  viewport.addEventListener("scroll", scheduleUpdate);
  window.addEventListener("resize", scheduleReveal);
  document.addEventListener("focusin", scheduleReveal);
  scheduleUpdate();
}

const url = (kind) => document.querySelector(`link[data-app="${kind}"]`).href;
const { default: init } = await import(url("js"));
await init({ module_or_path: url("wasm") });
