/* Shared theme, bilingual EN/zh-CN switcher, segmented tabs, and copy helper for Rustack Pages. */
(function () {
  window.initRustackSite = function initRustackSite(zhMap, onLangChange) {
    let lang = "en";
    const enCache = {};

    document.querySelectorAll("[data-i18n]").forEach((el) => {
      enCache[el.dataset.i18n] = el.innerHTML;
    });

    function updateThemeBtn() {
      const btn = document.getElementById("themeBtn");
      if (!btn) return;
      const isDark = document.documentElement.classList.contains("dark");
      btn.textContent = lang === "zh" ? (isDark ? "浅色" : "深色") : (isDark ? "Light" : "Dark");
    }

    function applyLang(nextLang) {
      lang = nextLang === "zh" ? "zh" : "en";
      document.documentElement.lang = lang === "zh" ? "zh-CN" : "en";
      const langBtn = document.getElementById("langBtn");
      if (langBtn) langBtn.textContent = lang === "zh" ? "EN" : "中文";
      document.querySelectorAll("[data-i18n]").forEach((el) => {
        const key = el.dataset.i18n;
        if (lang === "zh" && zhMap && zhMap[key] !== undefined) {
          el.innerHTML = zhMap[key];
        } else if (enCache[key] !== undefined) {
          el.innerHTML = enCache[key];
        }
      });
      updateThemeBtn();
      try { localStorage.setItem("rustack_pages_lang", lang); } catch {}
      if (typeof onLangChange === "function") onLangChange(lang);
    }

    const langBtn = document.getElementById("langBtn");
    if (langBtn) {
      langBtn.addEventListener("click", () => applyLang(lang === "en" ? "zh" : "en"));
    }

    const themeBtn = document.getElementById("themeBtn");
    if (themeBtn) {
      themeBtn.addEventListener("click", () => {
        const nextDark = !document.documentElement.classList.contains("dark");
        document.documentElement.classList.toggle("dark", nextDark);
        try { localStorage.setItem("rustack_pages_theme", nextDark ? "dark" : "light"); } catch {}
        updateThemeBtn();
      });
    }

    document.querySelectorAll("[data-tab]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const group = btn.closest("[data-tab-group]");
        const targetId = btn.dataset.tab;
        if (!group || !targetId) return;
        group.querySelectorAll("[data-tab]").forEach((b) => {
          const on = b.dataset.tab === targetId;
          b.classList.toggle("active", on);
          b.setAttribute("aria-selected", on ? "true" : "false");
        });
        const container = group.parentElement;
        if (container) {
          container.querySelectorAll(":scope > .tab-panel").forEach((p) => {
            p.classList.toggle("active", p.id === "panel-" + targetId);
          });
        }
      });
    });

    document.querySelectorAll("[data-copy]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const target = document.getElementById(btn.dataset.copy);
        if (!target) return;
        const done = lang === "zh" ? "已复制" : "Copied";
        const orig = lang === "zh" ? "复制" : "Copy";
        navigator.clipboard?.writeText(target.textContent.trim()).then(() => {
          btn.textContent = done;
          setTimeout(() => { btn.textContent = orig; }, 1400);
        });
      });
    });

    try {
      const params = new URLSearchParams(location.search);
      const qLang = params.get("lang");
      const savedLang = localStorage.getItem("rustack_pages_lang");
      if (
        qLang === "zh" ||
        (!qLang && (savedLang === "zh" || (!savedLang && navigator.language.toLowerCase().startsWith("zh"))))
      ) {
        applyLang("zh");
      } else {
        updateThemeBtn();
        if (typeof onLangChange === "function") onLangChange("en");
      }
    } catch {
      updateThemeBtn();
      if (typeof onLangChange === "function") onLangChange("en");
    }
  };
})();
