(() => {
  const root = document.documentElement;
  const THEME_KEY = "mchub-site-theme";
  const TEXT_KEY = "mchub-site-text-size";

  function preferredTheme() {
    try {
      const saved = localStorage.getItem(THEME_KEY);
      if (saved === "dark" || saved === "light") return saved;
    } catch (_) {}
    return window.matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark";
  }

  function applyTheme(theme, persist) {
    root.setAttribute("data-theme", theme);
    const btn = document.getElementById("theme-toggle");
    if (btn) {
      btn.setAttribute("aria-pressed", String(theme === "light"));
      const label = btn.querySelector("[data-theme-label]");
      if (label) label.textContent = theme === "light" ? "Light" : "Dark";
    }
    syncHeroPreview(theme);
    if (persist) {
      try { localStorage.setItem(THEME_KEY, theme); } catch (_) {}
    }
  }

  function applyTextSize(size, persist) {
    if (size === "large") {
      root.setAttribute("data-text-size", "large");
    } else {
      root.removeAttribute("data-text-size");
    }
    const btn = document.getElementById("text-size-toggle");
    if (btn) {
      btn.setAttribute("aria-pressed", String(size === "large"));
    }
    if (persist) {
      try { localStorage.setItem(TEXT_KEY, size); } catch (_) {}
    }
  }

  function syncHeroPreview(mode) {
    const img = document.getElementById("hero-preview-img");
    const trigger = document.getElementById("hero-preview-trigger");
    const buttons = document.querySelectorAll("[data-hero-mode]");
    if (!img || !trigger) return;
    const isLight = mode === "light";
    const src = isLight ? "./screenshots/home-light.png" : "./screenshots/home-dark.png";
    const alt = isLight
      ? "McHub Home screen in AetherFlow UI v2 light theme"
      : "McHub Home screen in AetherFlow UI v2 dark theme";
    img.src = src;
    img.alt = alt;
    trigger.dataset.shotSrc = src;
    trigger.dataset.shotTitle = isLight ? "Home — Light Theme" : "Home — Dark Theme";
    buttons.forEach((b) => {
      b.setAttribute("aria-pressed", String(b.dataset.heroMode === mode));
    });
  }

  // Initialize theme and text size
  applyTheme(preferredTheme(), false);
  try {
    if (localStorage.getItem(TEXT_KEY) === "large") {
      applyTextSize("large", false);
    }
  } catch (_) {}

  const themeBtn = document.getElementById("theme-toggle");
  if (themeBtn) {
    themeBtn.addEventListener("click", () => {
      const next = root.getAttribute("data-theme") === "light" ? "dark" : "light";
      applyTheme(next, true);
    });
  }

  const textBtn = document.getElementById("text-size-toggle");
  if (textBtn) {
    textBtn.addEventListener("click", () => {
      const next = root.getAttribute("data-text-size") === "large" ? "normal" : "large";
      applyTextSize(next, true);
    });
  }

  document.querySelectorAll("[data-hero-mode]").forEach((btn) => {
    btn.addEventListener("click", () => {
      syncHeroPreview(btn.dataset.heroMode === "light" ? "light" : "dark");
    });
  });

  // Quick Start tabs
  const tabs = Array.from(document.querySelectorAll("[data-qs-tab]"));
  const panels = Array.from(document.querySelectorAll("[data-qs-panel]"));

  function selectTab(id) {
    tabs.forEach((tab) => {
      const active = tab.dataset.qsTab === id;
      tab.setAttribute("aria-selected", String(active));
      tab.tabIndex = active ? 0 : -1;
    });
    panels.forEach((panel) => {
      panel.hidden = panel.dataset.qsPanel !== id;
    });
  }

  tabs.forEach((tab, idx) => {
    tab.addEventListener("click", () => selectTab(tab.dataset.qsTab));
    tab.addEventListener("keydown", (e) => {
      if (e.key === "ArrowRight" || e.key === "ArrowLeft") {
        e.preventDefault();
        const nextIdx = (idx + (e.key === "ArrowRight" ? 1 : -1) + tabs.length) % tabs.length;
        selectTab(tabs[nextIdx].dataset.qsTab);
        tabs[nextIdx].focus();
      }
    });
  });

  // Copy buttons
  const liveStatus = document.getElementById("copy-live-status");
  document.querySelectorAll("[data-copy-target]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const target = document.getElementById(btn.dataset.copyTarget);
      if (!target) return;
      const text = target.textContent || "";
      try {
        await navigator.clipboard.writeText(text);
        const label = btn.querySelector("[data-copy-label]");
        if (label) {
          const orig = label.textContent;
          label.textContent = "Copied";
          if (liveStatus) liveStatus.textContent = "Snippet copied to clipboard.";
          setTimeout(() => { label.textContent = orig; }, 1800);
        }
      } catch (_) {}
    });
  });

  // Accessible Screenshot Lightbox
  const dialog = document.getElementById("lightbox");
  const lbImg = document.getElementById("lightbox-img");
  const lbTitle = document.getElementById("lightbox-caption");
  const lbPrev = document.getElementById("lightbox-prev");
  const lbNext = document.getElementById("lightbox-next");
  const lbClose = document.getElementById("lightbox-close");
  const galleryTriggers = Array.from(document.querySelectorAll("[data-gallery-item]"));
  let currentIndex = 0;

  function openLightbox(src, title, index) {
    if (!dialog || !lbImg || !lbTitle) return;
    lbImg.src = src;
    lbImg.alt = title;
    lbTitle.textContent = title;
    currentIndex = index;
    if (typeof dialog.showModal === "function" && !dialog.open) {
      dialog.showModal();
    }
  }

  function stepGallery(delta) {
    if (!galleryTriggers.length) return;
    currentIndex = (currentIndex + delta + galleryTriggers.length) % galleryTriggers.length;
    const item = galleryTriggers[currentIndex];
    openLightbox(item.dataset.shotSrc, item.dataset.shotTitle, currentIndex);
  }

  document.querySelectorAll("[data-shot-src]").forEach((trigger) => {
    trigger.addEventListener("click", () => {
      const gIdx = galleryTriggers.indexOf(trigger);
      openLightbox(trigger.dataset.shotSrc, trigger.dataset.shotTitle, gIdx >= 0 ? gIdx : 0);
    });
  });

  if (lbPrev) lbPrev.addEventListener("click", () => stepGallery(-1));
  if (lbNext) lbNext.addEventListener("click", () => stepGallery(1));
  if (lbClose && dialog) lbClose.addEventListener("click", () => dialog.close());

  if (dialog) {
    dialog.addEventListener("click", (e) => {
      if (e.target === dialog) dialog.close();
    });
    dialog.addEventListener("keydown", (e) => {
      if (e.key === "ArrowLeft") { e.preventDefault(); stepGallery(-1); }
      if (e.key === "ArrowRight") { e.preventDefault(); stepGallery(1); }
    });
  }
})();
