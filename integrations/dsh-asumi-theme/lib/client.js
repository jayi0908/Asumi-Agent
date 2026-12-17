/**
 * dsh-asumi-theme — 錦 あすみ theme for DeepSeek Harness / DSHU.
 *
 * Self-contained browser module with ZERO external runtime imports:
 *   - Frost-blue & twilight-indigo glass tokens (Light + Dark)
 *   - Procedural 60fps crystal snowfall + aurora + soft Asumi portrait backdrop
 *   - Top-right theme & companion control pill (never obscured by bottom-right pet)
 *   - Draggable & collapsible Chibi Asumi companion widget with live bilingual whispers
 *   - Safe CSS scoping: never overrides `position` on Radix/Floating-UI portal divs
 */
window.__ModuleLoader__.load({
  id: 'dsh-asumi-theme',
  factory() {
    const PACKAGE_ID = 'dsh-asumi-theme'
    const THEME_BIND_ATTEMPTS = 40
    const THEME_BIND_INTERVAL_MS = 100
    const STORAGE_KEY = 'dsh-asumi-theme:prefs:v2'
    const HEALTH_POLL_MS = 6000

    // Undo DSH's module-loader unowned-style sweep before mounting our own sheet.
    for (const el of document.querySelectorAll(`style[data-plugin="${PACKAGE_ID}"]`)) {
      el.removeAttribute('data-plugin')
    }

    function loadPrefs() {
      try {
        const p = JSON.parse(window.localStorage.getItem(STORAGE_KEY) || '{}')
        return {
          snow: p.snow !== false,
          aurora: p.aurora !== false,
          portrait: p.portrait !== false,
          widget: p.widget !== false,
          widgetCollapsed: Boolean(p.widgetCollapsed),
          widgetX: typeof p.widgetX === 'number' ? p.widgetX : null,
          widgetY: typeof p.widgetY === 'number' ? p.widgetY : null,
          syncMood: p.syncMood !== false,
          intensity: typeof p.intensity === 'number' ? Math.max(0.2, Math.min(1.6, p.intensity)) : 0.78
        }
      } catch {
        return {
          snow: true,
          aurora: true,
          portrait: true,
          widget: true,
          widgetCollapsed: false,
          widgetX: null,
          widgetY: null,
          syncMood: true,
          intensity: 0.78
        }
      }
    }

    function savePrefs(prefs) {
      try {
        window.localStorage.setItem(STORAGE_KEY, JSON.stringify(prefs))
      } catch {
        /* ignore */
      }
    }

    const ASUMI_TOKENS = {
      '--dsw-alias-bg-base': {
        light: 'rgba(244, 248, 255, 0.92)',
        dark: 'rgba(13, 19, 36, 0.92)'
      },
      '--dsw-alias-bg-layer-1': {
        light: 'rgba(248, 251, 255, 0.93)',
        dark: 'rgba(17, 24, 46, 0.92)'
      },
      '--dsw-alias-bg-layer-2': {
        light: 'rgba(245, 249, 255, 0.94)',
        dark: 'rgba(19, 27, 52, 0.94)'
      },
      '--dsw-alias-bg-layer-3': {
        light: 'rgba(236, 242, 254, 0.95)',
        dark: 'rgba(26, 36, 66, 0.95)'
      },
      '--dsw-alias-bg-mask-1': {
        light: 'rgba(18, 26, 48, 0.36)',
        dark: 'rgba(6, 9, 20, 0.56)'
      },
      '--dsw-mask-blur': {
        light: 'blur(10px)',
        dark: 'blur(12px)'
      },
      '--dsw-alias-bg-overlay': { light: '#ffffff', dark: '#1c2442' },
      '--dsw-alias-bg-module-platform': {
        light: 'rgba(238, 243, 252, 0.86)',
        dark: 'rgba(22, 31, 58, 0.86)'
      },
      '--dsw-alias-bg-multi-select': { light: '#eef3fc', dark: '#18203a' },
      '--dsw-alias-bg-document-preview': {
        light: 'rgba(237, 242, 251, 0.93)',
        dark: 'rgba(15, 20, 40, 0.93)'
      },
      '--dsw-alias-bg-skeleton': {
        light: 'rgba(74, 92, 196, 0.08)',
        dark: 'rgba(138, 180, 248, 0.10)'
      },
      '--dsw-specific-sidebar-fill': {
        light: 'rgba(232, 240, 254, 0.64)',
        dark: 'rgba(11, 17, 32, 0.58)'
      },
      '--dsw-specific-selector': { light: '#ebf1fc', dark: '#212b4c' },
      '--dsw-specific-input-major': {
        light: 'rgba(255, 255, 255, 0.72)',
        dark: 'rgba(13, 21, 40, 0.62)'
      },
      '--dsw-specific-login-input': { light: '#ffffff', dark: '#151c33' },
      '--dsw-specific-tip': { light: '#ebf1fc', dark: '#212b4c' },
      '--dsw-specific-bubble': {
        light: 'rgba(228, 238, 255, 0.80)',
        dark: 'rgba(30, 44, 78, 0.72)'
      },
      '--dsw-specific-bubble-highlight': { light: '#dce7fb', dark: '#2d3963' },
      '--dsw-specific-sidebar-nav-item-hover': {
        light: 'rgba(92, 118, 214, 0.10)',
        dark: 'rgba(138, 180, 248, 0.12)'
      },
      '--dsw-specific-sidebar-nav-item-active': {
        light: 'rgba(92, 118, 214, 0.18)',
        dark: 'rgba(138, 180, 248, 0.19)'
      },
      '--dsw-specific-sidebar-nav-item-active-accent': {
        light: '#eaf2ff',
        dark: '#182442'
      },
      '--dsw-menu-surface-fill': {
        light: 'rgba(250, 252, 255, 0.94)',
        dark: 'rgba(18, 25, 48, 0.94)'
      },
      '--dsw-specific-menu': {
        light: 'rgba(250, 252, 255, 0.94)',
        dark: 'rgba(18, 25, 48, 0.94)'
      },
      '--dsw-menu-backdrop-filter': {
        light: 'blur(22px) saturate(150%)',
        dark: 'blur(22px) saturate(150%)'
      },
      '--dsw-alias-border-l1': {
        light: 'rgba(66, 88, 168, 0.11)',
        dark: 'rgba(156, 192, 255, 0.14)'
      },
      '--dsw-alias-border-l2': {
        light: 'rgba(66, 88, 168, 0.18)',
        dark: 'rgba(156, 192, 255, 0.22)'
      },
      '--dsw-alias-border-l2-darkmode-thin': {
        light: 'rgba(66, 88, 168, 0.18)',
        dark: 'rgba(156, 192, 255, 0.18)'
      },
      '--dsw-alias-label-primary': { light: '#182038', dark: '#edf3ff' },
      '--dsw-alias-label-secondary': { light: '#475478', dark: '#b3c2e0' },
      '--dsw-alias-label-tertiary': { light: '#6a789d', dark: '#8091b8' },
      '--dsw-alias-label-dimmed': { light: '#9aa7c6', dark: '#546282' },
      '--dsw-alias-label-document-preview': { light: '#475478', dark: '#a8b8d8' },
      '--dsw-alias-menu-icon': { light: '#3b4a78', dark: '#c7d8fa' },
      '--dsw-alias-switch-thumb': { light: '#ffffff', dark: '#f4f8ff' },
      '--dsw-alias-brand-primary': { light: '#4a5cc4', dark: '#8ab4f8' },
      '--dsw-alias-brand-primary-new-colorprimary-new-color': {
        light: '#4a5cc4',
        dark: '#8ab4f8'
      },
      '--dsw-alias-brand-primary-invert': { light: '#ffffff', dark: '#0f162a' },
      '--dsw-alias-brand-text': { light: '#ffffff', dark: '#0f162a' },
      '--dsw-alias-label-primary-foreground': { light: '#ffffff', dark: '#0f162a' },
      '--dsw-alias-button-primary-fill': { light: '#4a5cc4', dark: '#7cb0fa' },
      '--dsw-alias-button-primary-hover': { light: '#3d4eb0', dark: '#9cc4ff' },
      '--dsw-alias-button-primary-dimmed': {
        light: 'rgba(74, 92, 196, 0.30)',
        dark: 'rgba(124, 176, 250, 0.32)'
      },
      '--dsw-alias-button-info-fill': { light: '#1a8b7a', dark: '#5fd4be' },
      '--dsw-alias-button-info-hover': { light: '#147566', dark: '#7ee5d2' },
      '--dsw-alias-button-elevated-fill': { light: '#ffffff', dark: '#212b4c' },
      '--dsw-alias-button-floating-fill': { light: '#ffffff', dark: '#1e2747' },
      '--dsw-alias-button-floating-hover': { light: '#eef4ff', dark: '#28345c' },
      '--dsw-alias-button-contrast-fill': { light: '#182038', dark: '#edf3ff' },
      '--dsw-alias-button-ghost-active-fill': {
        light: 'rgba(74, 92, 196, 0.14)',
        dark: 'rgba(138, 180, 248, 0.18)'
      },
      '--dsw-alias-button-ghost-active-hover': {
        light: 'rgba(74, 92, 196, 0.22)',
        dark: 'rgba(138, 180, 248, 0.26)'
      },
      '--dsw-alias-button-ghost-active-border': { light: '#5c70d6', dark: '#8ab4f8' },
      '--dsw-alias-button-tool-bar-fill': {
        light: 'rgba(74, 92, 196, 0.09)',
        dark: 'rgba(138, 180, 248, 0.16)'
      },
      '--dsw-alias-button-tool-bar-hover': {
        light: 'rgba(74, 92, 196, 0.15)',
        dark: 'rgba(138, 180, 248, 0.26)'
      },
      '--dsw-alias-button-tool-bar-fill-invisible': {
        light: 'rgba(255, 255, 255, 0.56)',
        dark: 'rgba(14, 18, 34, 0.50)'
      },
      '--dsw-alias-interactive-bg-hover': {
        light: 'rgba(74, 92, 196, 0.06)',
        dark: 'rgba(138, 180, 248, 0.11)'
      },
      '--dsw-alias-interactive-bg-active': {
        light: 'rgba(74, 92, 196, 0.12)',
        dark: 'rgba(138, 180, 248, 0.19)'
      },
      '--dsw-alias-interactive-bg-hover-solid': { light: '#eaf1fd', dark: '#232d50' },
      '--dsw-alias-interactive-bg-hover-accent': {
        light: 'rgba(74, 92, 196, 0.15)',
        dark: 'rgba(138, 180, 248, 0.26)'
      },
      '--dsw-alias-link': { light: '#0f766e', dark: '#7ee8d4' },
      '--dsw-alias-markdown-code-block': {
        light: 'rgba(241, 245, 253, 0.96)',
        dark: 'rgba(11, 15, 29, 0.95)'
      },
      '--dsw-alias-markdown-code-block-banner': {
        light: 'rgba(229, 236, 250, 0.98)',
        dark: 'rgba(16, 22, 42, 0.97)'
      }
    }

    const ASUMI_CSS = `
:root {
  --asumi-accent: #4a5cc4;
  --asumi-mint: #14b8a6;
  --asumi-ice: #8ab4f8;
  --asumi-glass: rgba(255, 255, 255, 0.82);
  --asumi-glass-border: rgba(74, 92, 196, 0.20);
  --asumi-center-scrim: rgba(248, 251, 255, 0.20);
  --asumi-text: #182038;
  --asumi-muted: #5a688c;
}

body[data-ds-dark-theme],
html[data-theme="dark"] {
  --asumi-accent: #8ab4f8;
  --asumi-mint: #5fd4be;
  --asumi-ice: #b8d4f8;
  --asumi-glass: rgba(18, 25, 48, 0.84);
  --asumi-glass-border: rgba(156, 192, 255, 0.22);
  --asumi-center-scrim: rgba(10, 15, 28, 0.16);
  --asumi-text: #edf3ff;
  --asumi-muted: #9eb0d6;
}

/* IMPORTANT: Never apply \`position: relative\` to \`body > div\`, because Radix /
   Floating-UI portals mount directly under \`body\` with \`position: fixed/absolute\`. */
#root,
#app {
  position: relative;
  z-index: 1;
}

.asumi-theme-backdrop {
  position: fixed;
  inset: 0;
  z-index: 0;
  pointer-events: none;
  overflow: hidden;
  background:
    radial-gradient(ellipse 85% 60% at 15% 10%, rgba(164, 196, 255, 0.42), transparent 62%),
    radial-gradient(ellipse 70% 55% at 88% 18%, rgba(132, 232, 212, 0.26), transparent 60%),
    radial-gradient(ellipse 80% 65% at 75% 92%, rgba(186, 174, 250, 0.32), transparent 65%),
    linear-gradient(160deg, #f3f7ff 0%, #ebf1fc 52%, #f4effd 100%);
  transition: opacity 0.35s ease;
}

body[data-ds-dark-theme] .asumi-theme-backdrop,
html[data-theme="dark"] .asumi-theme-backdrop {
  background:
    radial-gradient(ellipse 80% 55% at 18% 12%, rgba(88, 128, 224, 0.28), transparent 62%),
    radial-gradient(ellipse 65% 50% at 85% 16%, rgba(64, 204, 178, 0.18), transparent 58%),
    radial-gradient(ellipse 75% 60% at 78% 88%, rgba(124, 102, 218, 0.24), transparent 64%),
    linear-gradient(165deg, #0b1021 0%, #11172c 48%, #161830 100%);
}

.asumi-theme-aurora {
  position: absolute;
  inset: -18%;
  opacity: 0.72;
  background:
    radial-gradient(circle at 28% 32%, rgba(140, 186, 255, 0.24), transparent 42%),
    radial-gradient(circle at 72% 65%, rgba(95, 212, 190, 0.18), transparent 44%);
  filter: blur(42px);
  animation: asumi-aurora-drift 22s ease-in-out infinite alternate;
  will-change: transform;
}

.asumi-theme-backdrop[data-aurora="off"] .asumi-theme-aurora {
  display: none;
}

@keyframes asumi-aurora-drift {
  0% { transform: translate3d(-2%, -1.5%, 0) scale(1); }
  50% { transform: translate3d(2.5%, 1.5%, 0) scale(1.04); }
  100% { transform: translate3d(-1%, 2.5%, 0) scale(1.02); }
}

/* Full-bleed cross-fading Asumi CG wallpaper layers (synced with Asumi Settings) */
.asumi-theme-bg-wrap {
  position: absolute;
  inset: -12px;
  pointer-events: none;
  user-select: none;
  transition: opacity 0.35s ease, filter 0.35s ease;
}

.asumi-theme-bg-layer {
  position: absolute;
  inset: 0;
  background-size: cover;
  background-position: center 22%;
  background-repeat: no-repeat;
  opacity: 0;
  transition: opacity 0.85s ease;
  will-change: opacity;
}

.asumi-theme-bg-layer.active {
  opacity: 1;
}

.asumi-theme-bg-veil {
  position: absolute;
  inset: 0;
  background: radial-gradient(ellipse 95% 85% at 55% 40%, transparent 14%, rgba(244, 248, 255, 0.20) 100%);
  pointer-events: none;
}

body[data-ds-dark-theme] .asumi-theme-bg-veil,
html[data-theme="dark"] .asumi-theme-bg-veil {
  background: radial-gradient(ellipse 95% 85% at 55% 40%, rgba(8, 12, 24, 0.03) 0%, rgba(8, 12, 24, 0.24) 100%);
}

/* ── Lighter Center Pane & Container-Safe Glass (DSH + DSHU) ─────────────
   IMPORTANT: Never apply \`backdrop-filter\`, \`filter\`, \`transform\`, or \`contain\`
   directly onto DSH/DSHU layout containers (\`_sidebarCol\`, \`_panel\`, \`[role="dialog"]\`,
   \`[data-composer-card]\`, \`[data-composer-dock]\`), because Chromium turns them into
   containing blocks for \`position: fixed\` descendants (clipping Windows's fixed
   sidebar toggle button or fixed popovers). Always attach blur to childless \`::before\`. */
[class*="_frame"],
[data-rightbar-col],
[class*="_sidebarCol"] > :is([class$="_root"], [class*="_root "]),
[class*="_sidebarCol"] > [data-slot="sidebar"] > :is([class$="_root"], [class*="_root "]) {
  background: transparent !important;
}

[class*="_centerCol"] {
  background: var(--asumi-center-scrim) !important;
}

[class*="_mainPanel"],
[class*="_centerCol"] :is([class$="_root"], [class*="_root "])[data-phase],
[class*="_centerCol"] :is([class$="_root"], [class*="_root "]):has([data-conversation-content]),
[class*="_mainPanel"][data-global-panel] > :is([class$="_page"], [class*="_page "]),
[class*="_mainPanel"][data-global-panel] > [data-slot="main"] > :is([class$="_page"], [class*="_page "]),
[data-conversation-content],
[data-conversation-scroll] {
  background: transparent !important;
}

/* Hide default full-pane ASCII whale watermark on home screen when Asumi CG wallpaper is active */
body:has(.asumi-theme-backdrop:not([data-portrait="off"])) canvas[data-home-whale] {
  display: none !important;
}

/* Floating code previews / undocked panels: crisp frost border (0.92–0.94 fill via tokens) */
[class*="_preview"],
[class*="_float"] {
  border: 1px solid var(--asumi-glass-border) !important;
}

/* Composer seat stays completely transparent; ONLY the bottom token stats line gets a
   theme-matched blurred capsule mask via a childless ::before pseudo-element. */
[data-content-phase="active"] [data-composer-seat],
[data-phase="active"] [data-composer-seat] {
  background: transparent !important;
}

[data-composer-seat] [data-composer-dock]:not(:empty) {
  position: relative;
  isolation: isolate;
  z-index: 1;
  padding: 3px 14px !important;
  margin-top: 2px;
}

[data-composer-seat] [data-composer-dock]:not(:empty)::before {
  content: "";
  position: absolute;
  inset: 1px 0 -1px 0;
  z-index: -1;
  border-radius: 999px;
  pointer-events: none;
  background: var(--dsw-specific-input-major);
  border: 1px solid rgba(74, 92, 196, 0.16);
  backdrop-filter: blur(14px) saturate(135%);
  -webkit-backdrop-filter: blur(14px) saturate(135%);
}

body[data-ds-dark-theme] [data-composer-seat] [data-composer-dock]:not(:empty)::before,
html[data-theme="dark"] [data-composer-seat] [data-composer-dock]:not(:empty)::before {
  border-color: rgba(138, 180, 248, 0.20);
}

[data-composer-card] {
  isolation: isolate;
  border: 1px solid rgba(74, 92, 196, 0.24) !important;
  box-shadow: 0 10px 28px rgba(15, 23, 52, 0.14), inset 0 1px 0 rgba(255, 255, 255, 0.28) !important;
}

[data-composer-card]::before {
  content: "";
  position: absolute;
  inset: 0;
  z-index: -1;
  border-radius: inherit;
  pointer-events: none;
  backdrop-filter: blur(14px) saturate(135%);
  -webkit-backdrop-filter: blur(14px) saturate(135%);
}

body[data-ds-dark-theme] [data-composer-card],
html[data-theme="dark"] [data-composer-card] {
  border: 1px solid rgba(138, 180, 248, 0.34) !important;
  box-shadow: 0 10px 32px rgba(6, 10, 24, 0.34), inset 0 1px 0 rgba(255, 255, 255, 0.06) !important;
}

/* ── Center Hero Headline SD Sticker (replaces default DeepSeek whale icon) ─ */
[class*="_fishHitbox"] > *,
[class*="_fishHitbox"] svg {
  display: none !important;
}

[class*="_fishHitbox"]::before {
  content: "";
  display: block;
  width: 84px;
  height: 84px;
  background: url("/dsh-asumi/assets/asumi-icon-hero.png") center / contain no-repeat;
  filter: drop-shadow(0 8px 18px rgba(8, 14, 32, 0.40));
  image-rendering: -webkit-optimize-contrast;
  transition: transform 0.22s cubic-bezier(0.34, 1.56, 0.64, 1);
}

[class*="_fishHitbox"]:hover::before {
  transform: translateY(-4px) rotate(-4deg) scale(1.06);
}

.asumi-theme-backdrop[data-portrait="off"] .asumi-theme-bg-wrap {
  display: none;
}

.asumi-theme-snow {
  position: absolute;
  inset: 0;
  width: 100%;
  height: 100%;
  display: block;
}

@media (prefers-reduced-motion: reduce) {
  .asumi-theme-aurora,
  .asumi-theme-portrait,
  .asumi-widget-avatar {
    animation: none !important;
  }
}

::-webkit-scrollbar-thumb {
  background: rgba(138, 180, 248, 0.28);
  border-radius: 999px;
}
::-webkit-scrollbar-thumb:hover {
  background: rgba(138, 180, 248, 0.48);
}

/* ── Top-Right Companion Control Pill (clear of bottom-right desktop pet) ── */
.asumi-companion-pill {
  position: fixed;
  top: var(--asumi-pill-top, 10px);
  right: var(--asumi-pill-right, 16px);
  z-index: 9500;
  -webkit-app-region: no-drag;
  display: inline-flex;
  align-items: center;
  gap: 7px;
  padding: 5px 11px;
  border-radius: 999px;
  border: 1px solid var(--asumi-glass-border);
  background: var(--asumi-glass);
  backdrop-filter: blur(14px) saturate(140%);
  -webkit-backdrop-filter: blur(14px) saturate(140%);
  color: var(--asumi-text);
  font-size: 11.5px;
  font-weight: 500;
  cursor: pointer;
  box-shadow: 0 4px 16px rgba(10, 16, 36, 0.18);
  transition: transform 0.16s ease, border-color 0.16s ease, box-shadow 0.16s ease, right 0.16s ease, top 0.16s ease;
  user-select: none;
}

.asumi-companion-pill:hover {
  transform: translateY(-1px);
  border-color: var(--asumi-accent);
  box-shadow: 0 6px 20px rgba(74, 92, 196, 0.24);
}

.asumi-companion-dot {
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: var(--asumi-muted);
  transition: background 0.25s ease, box-shadow 0.25s ease;
}

.asumi-companion-pill[data-online="true"] .asumi-companion-dot {
  background: var(--asumi-mint);
  box-shadow: 0 0 8px var(--asumi-mint);
}

.asumi-companion-panel {
  position: fixed;
  top: var(--asumi-panel-top, 46px);
  right: var(--asumi-pill-right, 16px);
  z-index: 9501;
  -webkit-app-region: no-drag;
  width: 272px;
  padding: 14px;
  border-radius: 14px;
  border: 1px solid var(--asumi-glass-border);
  background: var(--asumi-glass);
  backdrop-filter: blur(18px) saturate(150%);
  -webkit-backdrop-filter: blur(18px) saturate(150%);
  color: var(--asumi-text);
  box-shadow: 0 14px 36px rgba(8, 12, 30, 0.36);
  font-size: 12px;
  line-height: 1.45;
}

.asumi-companion-panel[hidden] {
  display: none;
}

.asumi-panel-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  margin-bottom: 10px;
  padding-bottom: 8px;
  border-bottom: 1px solid var(--asumi-glass-border);
}

.asumi-panel-title {
  font-weight: 650;
  font-size: 13px;
  display: flex;
  align-items: center;
  gap: 6px;
}

.asumi-panel-status {
  font-size: 11px;
  color: var(--asumi-muted);
}

.asumi-panel-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  padding: 5px 0;
}

.asumi-panel-row input[type="checkbox"] {
  accent-color: var(--asumi-accent);
  cursor: pointer;
}

.asumi-panel-row input[type="range"] {
  width: 112px;
  accent-color: var(--asumi-accent);
  cursor: pointer;
}

.asumi-panel-actions {
  display: grid;
  grid-template-columns: repeat(2, 1fr);
  gap: 6px;
  margin-top: 10px;
  padding-top: 10px;
  border-top: 1px solid var(--asumi-glass-border);
}

.asumi-panel-btn {
  padding: 6px 8px;
  border-radius: 8px;
  border: 1px solid var(--asumi-glass-border);
  background: rgba(138, 180, 248, 0.11);
  color: var(--asumi-text);
  font: inherit;
  font-size: 11.5px;
  font-weight: 500;
  cursor: pointer;
  transition: background 0.14s ease, border-color 0.14s ease;
}

.asumi-panel-btn:hover {
  background: rgba(138, 180, 248, 0.24);
  border-color: var(--asumi-accent);
}

/* ── Draggable Chibi Asumi Companion Card (inspired by Luna widget) ──────── */
.asumi-widget {
  position: fixed;
  left: 256px;
  bottom: 18px;
  z-index: 9400;
  -webkit-app-region: no-drag;
  display: flex;
  align-items: flex-end;
  gap: 10px;
  user-select: none;
  -webkit-user-select: none;
  pointer-events: auto;
}

.asumi-widget[hidden] {
  display: none;
}

.asumi-widget-avatar-wrap {
  position: relative;
  width: 74px;
  height: 74px;
  flex-shrink: 0;
  cursor: grab;
  transition: transform 0.2s cubic-bezier(0.34, 1.56, 0.64, 1);
}

.asumi-widget-avatar-wrap:active {
  cursor: grabbing;
}

.asumi-widget-avatar-wrap.hop {
  transform: translateY(-9px) scale(1.06);
}

.asumi-widget-avatar {
  width: 100%;
  height: 100%;
  object-fit: contain;
  display: block;
  pointer-events: none;
  filter: drop-shadow(0 6px 14px rgba(10, 16, 40, 0.34));
  animation: asumi-widget-bob 3.6s ease-in-out infinite;
}

@keyframes asumi-widget-bob {
  0%, 100% { transform: translateY(0); }
  50% { transform: translateY(-4px); }
}

.asumi-widget-bubble {
  max-width: 248px;
  padding: 9px 12px;
  border-radius: 14px 14px 14px 4px;
  border: 1px solid var(--asumi-glass-border);
  background: var(--asumi-glass);
  backdrop-filter: blur(16px) saturate(145%);
  -webkit-backdrop-filter: blur(16px) saturate(145%);
  color: var(--asumi-text);
  box-shadow: 0 8px 24px rgba(8, 12, 32, 0.26);
  transition: opacity 0.2s ease, transform 0.2s ease;
}

.asumi-widget[data-collapsed="true"] .asumi-widget-bubble {
  display: none;
}

.asumi-widget-meta {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  margin-bottom: 4px;
  font-size: 10.5px;
  color: var(--asumi-accent);
  font-weight: 600;
}

.asumi-widget-collapse {
  border: none;
  background: transparent;
  color: var(--asumi-muted);
  font-size: 13px;
  line-height: 1;
  padding: 0 3px;
  cursor: pointer;
}

.asumi-widget-collapse:hover {
  color: var(--asumi-text);
}

.asumi-widget-zh {
  font-size: 12px;
  font-weight: 600;
  line-height: 1.45;
  color: var(--asumi-text);
}

.asumi-widget-ja {
  font-size: 11px;
  line-height: 1.4;
  color: var(--asumi-muted);
  margin-top: 2px;
}
`

    const WHISPERS = {
      asumi: [
        { zh: '那个，先輩……今天要从什么开始呢？', ja: 'あの、先輩……今日は何から始めましょうか？' },
        { zh: '有先輩在旁边，感觉特别安心呢。', ja: '先輩がそばにいてくれて、すごく安心できます。' },
        { zh: '作为书記，整理资料和代码也可以交给我哦。', ja: '書記として、資料の整理も任せてくださいね。' },
        { zh: '累了的话请休息一下，便利店的肉包还热着呢。', ja: '疲れたら少し休んでくださいね、肉まんも温かいですよ。' },
        { zh: '肩膀酸了吗？我的按摩技术可是很拿手的哦。', ja: '肩が凝っていませんか？　マッサージは得意なんですよ。' }
      ],
      thinking: {
        zh: '正在认真思考中，请稍微等一下哦先輩……',
        ja: 'はい、確認してみますね。少しだけお待ちください……'
      }
    }

    function drawSnowflake(ctx, x, y, radius, rotation, alpha, tint) {
      ctx.save()
      ctx.translate(x, y)
      ctx.rotate(rotation)
      ctx.globalAlpha = alpha
      ctx.strokeStyle = tint
      ctx.lineWidth = Math.max(0.8, radius * 0.14)
      ctx.lineCap = 'round'
      for (let i = 0; i < 6; i++) {
        ctx.beginPath()
        ctx.moveTo(0, 0)
        ctx.lineTo(0, -radius)
        const b = radius * 0.58
        const s = radius * 0.26
        ctx.moveTo(0, -b)
        ctx.lineTo(-s, -b - s * 0.7)
        ctx.moveTo(0, -b)
        ctx.lineTo(s, -b - s * 0.7)
        ctx.stroke()
        ctx.rotate(Math.PI / 3)
      }
      ctx.restore()
    }

    function isDarkMode() {
      return (
        document.body.hasAttribute('data-ds-dark-theme') ||
        document.documentElement.getAttribute('data-theme') === 'dark' ||
        window.matchMedia('(prefers-color-scheme: dark)').matches
      )
    }

    function sendAsumiEvent(payload) {
      return fetch('/dsh-asumi/event', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(payload)
      }).catch(() => {})
    }

    function mountBackdrop(getPrefs) {
      const root = document.createElement('div')
      root.className = 'asumi-theme-backdrop'
      root.dataset.asumiBackdrop = 'true'

      const aurora = document.createElement('div')
      aurora.className = 'asumi-theme-aurora'

      const bgWrap = document.createElement('div')
      bgWrap.className = 'asumi-theme-bg-wrap'
      const bgLayerA = document.createElement('div')
      bgLayerA.className = 'asumi-theme-bg-layer'
      const bgLayerB = document.createElement('div')
      bgLayerB.className = 'asumi-theme-bg-layer'
      const bgVeil = document.createElement('div')
      bgVeil.className = 'asumi-theme-bg-veil'
      bgWrap.append(bgLayerA, bgLayerB, bgVeil)

      const canvas = document.createElement('canvas')
      canvas.className = 'asumi-theme-snow'

      root.append(aurora, bgWrap, canvas)
      document.body.prepend(root)

      let bgState = {
        enabled: true,
        opacity: 0.36,
        blur: 1.5,
        intervalSecs: 300,
        activeId: '',
        activeUrl: '',
        offlineFallback: false,
        items: []
      }
      let activeSlot = 'A'
      let shownUrl = ''
      let lastOfflineSwitch = Date.now()

      function crossFadeTo(url) {
        if (!url || url === shownUrl) return
        const img = new Image()
        img.onload = () => {
          shownUrl = url
          const nextEl = activeSlot === 'A' ? bgLayerB : bgLayerA
          const prevEl = activeSlot === 'A' ? bgLayerA : bgLayerB
          nextEl.style.backgroundImage = `url("${url}")`
          nextEl.classList.add('active')
          prevEl.classList.remove('active')
          activeSlot = activeSlot === 'A' ? 'B' : 'A'
        }
        img.src = url
      }

      function pickOfflineNext() {
        const list = bgState.items || []
        if (list.length === 0) return
        const pool = list.length > 1 ? list.filter((it) => it.url !== shownUrl) : list
        const chosen = pool[Math.floor(Math.random() * pool.length)]
        if (chosen && chosen.url) {
          bgState.activeId = chosen.id
          bgState.activeUrl = chosen.url
          lastOfflineSwitch = Date.now()
          crossFadeTo(chosen.url)
        }
      }

      function applyBackgroundPayload(payload) {
        if (!payload || !payload.ok) return
        bgState = {
          enabled: payload.enabled !== false,
          opacity: typeof payload.opacity === 'number' ? payload.opacity : 0.36,
          blur: typeof payload.blur === 'number' ? payload.blur : 1.5,
          intervalSecs: typeof payload.intervalSecs === 'number' ? payload.intervalSecs : 300,
          activeId: payload.activeId || '',
          activeUrl: payload.activeUrl || '',
          offlineFallback: Boolean(payload.offlineFallback),
          items: Array.isArray(payload.items) ? payload.items : []
        }
        if (bgState.enabled) {
          if (bgState.offlineFallback) {
            if (!shownUrl) {
              pickOfflineNext()
            } else if (
              bgState.intervalSecs > 0 &&
              Date.now() - lastOfflineSwitch >= bgState.intervalSecs * 1000
            ) {
              pickOfflineNext()
            }
          } else if (bgState.activeUrl) {
            crossFadeTo(bgState.activeUrl)
          }
        }
        applyStyleState()
      }

      async function pollBackgrounds() {
        try {
          const res = await fetch('/dsh-asumi/backgrounds', { cache: 'no-store' })
          if (res.ok) applyBackgroundPayload(await res.json())
        } catch {
          /* ignore */
        }
      }

      async function nextBackground() {
        try {
          const res = await fetch('/dsh-asumi/backgrounds/next', { method: 'POST' })
          if (res.ok) {
            const data = await res.json()
            if (data && data.ok) {
              applyBackgroundPayload(data)
              return
            }
          }
        } catch {
          /* fall back to offline random rotation */
        }
        pickOfflineNext()
      }

      const ctx2d = canvas.getContext('2d')
      const particles = []
      const PARTICLE_COUNT = 42
      let width = 0
      let height = 0
      let rafId = null
      let lastTime = 0

      function resize() {
        const dpr = Math.min(window.devicePixelRatio || 1, 2)
        width = window.innerWidth
        height = window.innerHeight
        canvas.width = Math.max(1, Math.round(width * dpr))
        canvas.height = Math.max(1, Math.round(height * dpr))
        if (ctx2d) ctx2d.setTransform(dpr, 0, 0, dpr, 0, 0)
      }

      function spawn(randomY) {
        const isCrystal = Math.random() < 0.38
        return {
          x: Math.random() * Math.max(width, 1280),
          y: randomY ? Math.random() * Math.max(height, 800) : -20,
          r: isCrystal ? 4.5 + Math.random() * 5.5 : 1.5 + Math.random() * 2.4,
          vy: 12 + Math.random() * 22,
          vx: -6 + Math.random() * 14,
          phase: Math.random() * Math.PI * 2,
          rot: Math.random() * Math.PI * 2,
          vrot: (Math.random() - 0.5) * 0.45,
          alpha: isCrystal ? 0.16 + Math.random() * 0.24 : 0.18 + Math.random() * 0.32,
          isCrystal,
          mint: Math.random() < 0.24
        }
      }

      resize()
      for (let i = 0; i < PARTICLE_COUNT; i++) particles.push(spawn(true))
      const reducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)')

      function applyStyleState() {
        const prefs = getPrefs()
        root.style.opacity = '1'
        root.dataset.aurora = prefs.aurora ? 'on' : 'off'
        root.dataset.portrait = prefs.portrait && bgState.enabled ? 'on' : 'off'
        const rawOp = typeof bgState.opacity === 'number' ? bgState.opacity : 0.48
        const liftedOp = Math.min(0.88, rawOp * 1.38)
        const scaledOpacity = Math.max(
          0.08,
          Math.min(0.95, liftedOp * (prefs.intensity / 0.78))
        )
        bgWrap.style.opacity = String(scaledOpacity)
        const effBlur = (bgState.blur || 0) * 0.35
        bgWrap.style.filter = effBlur > 0.15 ? `blur(${effBlur.toFixed(2)}px)` : 'none'
        canvas.style.display = prefs.snow ? 'block' : 'none'
      }

      function frame(now) {
        rafId = window.requestAnimationFrame(frame)
        const prefs = getPrefs()
        if (!prefs.snow || document.hidden || reducedMotion.matches || !ctx2d) {
          lastTime = now
          return
        }
        // Cap snowfall to ~30fps to halve background GPU usage.
        if (lastTime && now - lastTime < 32) return
        const dt = lastTime ? Math.min(0.06, (now - lastTime) / 1000) : 0.033
        lastTime = now

        ctx2d.clearRect(0, 0, width, height)
        const dark = isDarkMode()
        for (const p of particles) {
          p.phase += dt * 0.9
          p.x += (p.vx + Math.sin(p.phase) * 8) * dt
          p.y += p.vy * dt
          p.rot += p.vrot * dt

          if (p.y > height + 24 || p.x < -30 || p.x > width + 30) {
            Object.assign(p, spawn(false))
          }

          const tint = p.mint
            ? dark
              ? 'rgba(126, 232, 212, 0.92)'
              : 'rgba(20, 168, 148, 0.65)'
            : dark
              ? 'rgba(204, 224, 255, 0.92)'
              : 'rgba(104, 132, 214, 0.55)'

          if (p.isCrystal) {
            drawSnowflake(ctx2d, p.x, p.y, p.r, p.rot, p.alpha, tint)
          } else {
            ctx2d.save()
            ctx2d.globalAlpha = p.alpha
            ctx2d.fillStyle = tint
            ctx2d.beginPath()
            ctx2d.arc(p.x, p.y, p.r, 0, Math.PI * 2)
            ctx2d.fill()
            ctx2d.restore()
          }
        }
      }

      applyStyleState()
      void pollBackgrounds()
      const bgPollId = window.setInterval(() => {
        if (!document.hidden) void pollBackgrounds()
      }, 5000)
      window.addEventListener('resize', resize)
      rafId = window.requestAnimationFrame(frame)

      return {
        refresh: applyStyleState,
        nextBackground,
        dispose() {
          window.clearInterval(bgPollId)
          if (rafId !== null) window.cancelAnimationFrame(rafId)
          window.removeEventListener('resize', resize)
          root.remove()
        }
      }
    }

    function mountCompanionUI(getPrefs, setPrefs, onNextBg) {
      let liveState = { ok: false, companionshipDays: 1 }
      let whisperIdx = 0
      let isThinking = false

      // 1. Top-right pill & popover
      const pill = document.createElement('button')
      pill.type = 'button'
      pill.className = 'asumi-companion-pill'
      pill.dataset.online = 'false'
      pill.innerHTML =
        '<span class="asumi-companion-dot"></span><span class="asumi-pill-label">❄ あすみ</span>'

      const panel = document.createElement('div')
      panel.className = 'asumi-companion-panel'
      panel.hidden = true

      const prefs = getPrefs()
      panel.innerHTML =
        '<div class="asumi-panel-head">' +
          '<div class="asumi-panel-title">❄ 錦 あすみ · 冬雪主题</div>' +
          '<div class="asumi-panel-status" data-asumi-status>连接检测中…</div>' +
        '</div>' +
        '<label class="asumi-panel-row"><span>飘雪结晶</span><input type="checkbox" data-pref="snow" ' + (prefs.snow ? 'checked' : '') + ' /></label>' +
        '<label class="asumi-panel-row"><span>极光氛围</span><input type="checkbox" data-pref="aurora" ' + (prefs.aurora ? 'checked' : '') + ' /></label>' +
        '<label class="asumi-panel-row"><span>主题背景 CG</span><input type="checkbox" data-pref="portrait" ' + (prefs.portrait ? 'checked' : '') + ' /></label>' +
        '<label class="asumi-panel-row"><span>页面 Q 版陪伴挂件</span><input type="checkbox" data-pref="widget" ' + (prefs.widget ? 'checked' : '') + ' /></label>' +
        '<label class="asumi-panel-row"><span>思考时同步桌宠表情</span><input type="checkbox" data-pref="syncMood" ' + (prefs.syncMood ? 'checked' : '') + ' /></label>' +
        '<label class="asumi-panel-row"><span>背景清晰度</span><input type="range" min="0.2" max="1.6" step="0.05" data-pref="intensity" value="' + prefs.intensity + '" /></label>' +
        '<div class="asumi-panel-actions">' +
          '<button type="button" class="asumi-panel-btn" data-action="next-bg" style="grid-column:1 / -1">换一张背景 CG</button>' +
          '<button type="button" class="asumi-panel-btn" data-action="glad">开心表情</button>' +
          '<button type="button" class="asumi-panel-btn" data-action="serious">认真模式</button>' +
          '<button type="button" class="asumi-panel-btn" data-action="ghost">透明陪伴</button>' +
          '<button type="button" class="asumi-panel-btn" data-action="always">常驻桌面</button>' +
        '</div>'

      // 2. Draggable Chibi Asumi companion card (bottom-left of main area)
      const widget = document.createElement('div')
      widget.className = 'asumi-widget'
      widget.dataset.collapsed = prefs.widgetCollapsed ? 'true' : 'false'
      widget.hidden = !prefs.widget
      if (prefs.widgetX !== null && prefs.widgetY !== null) {
        widget.style.left = `${prefs.widgetX}px`
        widget.style.top = `${prefs.widgetY}px`
        widget.style.bottom = 'auto'
      }

      const avatarWrap = document.createElement('div')
      avatarWrap.className = 'asumi-widget-avatar-wrap'
      avatarWrap.title = '点击互动 / 拖拽移动'
      const avatarImg = document.createElement('img')
      avatarImg.className = 'asumi-widget-avatar'
      avatarImg.src = '/dsh-asumi/assets/asumi-sd.png'
      avatarImg.alt = '錦 あすみ'
      avatarWrap.append(avatarImg)

      const bubble = document.createElement('div')
      bubble.className = 'asumi-widget-bubble'
      bubble.innerHTML =
        '<div class="asumi-widget-meta">' +
          '<span data-widget-badge>❄ 錦 あすみ</span>' +
          '<button type="button" class="asumi-widget-collapse" title="收起气泡">−</button>' +
        '</div>' +
        '<div class="asumi-widget-zh" data-widget-zh></div>' +
        '<div class="asumi-widget-ja" data-widget-ja></div>'

      widget.append(avatarWrap, bubble)
      document.body.append(pill, panel, widget)

      // Keep the companion pill cleanly clear of all native buttons on BOTH platforms:
      // - Windows/Linux: sit in the empty top titlebar strip left of minimize/maximize/close.
      // - macOS: dynamically sit left of ConversationHeader's top-right utilities/corner
      //   buttons (旁问 / 更多操作 / 打开侧边栏) and never overlap an open right sidebar.
      const isMacPlatform = /Mac|iPhone|iPad/i.test(navigator.platform || navigator.userAgent || '')
      function syncTitlebarOverlayInset() {
        const rootStyle = document.documentElement.style
        const hasWinTitlebar = document.documentElement.hasAttribute('data-windows-titlebar')
        const wco = navigator.windowControlsOverlay

        if (hasWinTitlebar || !isMacPlatform) {
          if (wco && wco.visible && typeof wco.getTitlebarAreaRect === 'function') {
            const rect = wco.getTitlebarAreaRect()
            const rightReserved = Math.max(0, window.innerWidth - (rect.x + rect.width))
            const pillRight = Math.max(150, Math.round(rightReserved + 12))
            const pillTop = Math.max(6, Math.round((rect.height - 25) / 2))
            const panelTop = Math.max(42, Math.round(rect.height + 6))
            rootStyle.setProperty('--asumi-pill-right', `${pillRight}px`)
            rootStyle.setProperty('--asumi-pill-top', `${pillTop}px`)
            rootStyle.setProperty('--asumi-panel-top', `${panelTop}px`)
            return
          }
          rootStyle.setProperty('--asumi-pill-right', '152px')
          rootStyle.setProperty('--asumi-pill-top', '8px')
          rootStyle.setProperty('--asumi-panel-top', '44px')
          return
        }

        // macOS: measure top-right header controls & rightbar so zero native buttons are covered.
        let minBlockedLeft = window.innerWidth - 16
        let pillTop = 10

        const rightbar = document.querySelector('[data-rightbar-col]')
        if (rightbar) {
          const rbRect = rightbar.getBoundingClientRect()
          if (rbRect.width > 8 && rbRect.left > 240) {
            minBlockedLeft = Math.min(minBlockedLeft, rbRect.left - 12)
          }
        }

        const headerRoot =
          document.querySelector('[class*="_centerCol"] header') || document.querySelector('header')
        if (headerRoot) {
          const controls = headerRoot.querySelectorAll(
            '[class*="_headerUtilities"], [class*="_headerCorner"]'
          )
          for (const el of controls) {
            const r = el.getBoundingClientRect()
            if (r.width > 2 && r.height > 2 && r.top >= 0 && r.top < 64) {
              minBlockedLeft = Math.min(minBlockedLeft, r.left - 10)
              pillTop = Math.max(8, Math.min(20, Math.round(r.top + r.height / 2 - 13)))
            }
          }
        }

        const pillRight = Math.max(16, Math.round(window.innerWidth - minBlockedLeft))
        rootStyle.setProperty('--asumi-pill-right', `${pillRight}px`)
        rootStyle.setProperty('--asumi-pill-top', `${pillTop}px`)
        rootStyle.setProperty('--asumi-panel-top', `${pillTop + 36}px`)
      }
      syncTitlebarOverlayInset()
      window.addEventListener('resize', syncTitlebarOverlayInset)
      const wcoObj = navigator.windowControlsOverlay
      if (wcoObj && typeof wcoObj.addEventListener === 'function') {
        wcoObj.addEventListener('geometrychange', syncTitlebarOverlayInset)
      }
      let layoutResizeObs = null
      if (typeof ResizeObserver === 'function') {
        layoutResizeObs = new ResizeObserver(() => syncTitlebarOverlayInset())
        const centerCol = document.querySelector('[class*="_centerCol"]')
        layoutResizeObs.observe(centerCol || document.body)
      }

      const labelEl = pill.querySelector('.asumi-pill-label')
      const statusEl = panel.querySelector('[data-asumi-status]')
      const badgeEl = widget.querySelector('[data-widget-badge]')
      const zhEl = widget.querySelector('[data-widget-zh]')
      const jaEl = widget.querySelector('[data-widget-ja]')
      const collapseBtn = widget.querySelector('.asumi-widget-collapse')

      function renderWhisper() {
        const days = liveState.companionshipDays || 1
        badgeEl.textContent = `❄ 錦 あすみ · 第 ${days} 天`
        if (isThinking) {
          zhEl.textContent = WHISPERS.thinking.zh
          jaEl.textContent = WHISPERS.thinking.ja
          return
        }
        const pool = WHISPERS.asumi
        const item = pool[whisperIdx % pool.length]
        zhEl.textContent = item.zh
        jaEl.textContent = item.ja
      }

      renderWhisper()

      collapseBtn.addEventListener('click', (e) => {
        e.stopPropagation()
        widget.dataset.collapsed = 'true'
        setPrefs({ widgetCollapsed: true })
      })

      // Drag + click interaction on chibi Asumi
      let dragStart = null
      let moved = false
      avatarWrap.addEventListener('pointerdown', (e) => {
        if (e.button !== 0) return
        const rect = widget.getBoundingClientRect()
        dragStart = {
          px: e.clientX,
          py: e.clientY,
          left: rect.left,
          top: rect.top
        }
        moved = false
        avatarWrap.setPointerCapture(e.pointerId)
      })
      avatarWrap.addEventListener('pointermove', (e) => {
        if (!dragStart) return
        const dx = e.clientX - dragStart.px
        const dy = e.clientY - dragStart.py
        if (!moved && Math.hypot(dx, dy) > 5) moved = true
        if (moved) {
          const x = Math.max(8, Math.min(window.innerWidth - 90, dragStart.left + dx))
          const y = Math.max(44, Math.min(window.innerHeight - 90, dragStart.top + dy))
          widget.style.left = `${Math.round(x)}px`
          widget.style.top = `${Math.round(y)}px`
          widget.style.bottom = 'auto'
        }
      })
      avatarWrap.addEventListener('pointerup', (e) => {
        if (!dragStart) return
        const wasMoved = moved
        dragStart = null
        moved = false
        if (wasMoved) {
          const rect = widget.getBoundingClientRect()
          setPrefs({ widgetX: Math.round(rect.left), widgetY: Math.round(rect.top) })
        } else {
          // Click: expand bubble if collapsed, hop, rotate whisper, and nudge desktop pet
          if (widget.dataset.collapsed === 'true') {
            widget.dataset.collapsed = 'false'
            setPrefs({ widgetCollapsed: false })
          } else {
            whisperIdx = (whisperIdx + 1) % 100
            renderWhisper()
          }
          avatarWrap.classList.add('hop')
          window.setTimeout(() => avatarWrap.classList.remove('hop'), 240)
          if (liveState.ok) {
            void sendAsumiEvent({ type: 'pet-state', state: 'glad' })
          }
        }
      })

      async function pollHealth() {
        try {
          const res = await fetch('/dsh-asumi/health')
          if (!res.ok) throw new Error('status')
          const data = await res.json()
          liveState = {
            ok: Boolean(data && data.ok),
            companionshipDays: (data && data.companionshipDays) || 1
          }
          pill.dataset.online = liveState.ok ? 'true' : 'false'
          labelEl.textContent = liveState.ok ? '❄ あすみ在线' : '❄ 桌宠未启动'
          statusEl.textContent = liveState.ok ? 'Asumi Desktop 已连接' : '未检测到桌宠服务'
          renderWhisper()
        } catch {
          liveState.ok = false
          pill.dataset.online = 'false'
          labelEl.textContent = '❄ あすみ主题'
          statusEl.textContent = '仅主题模式'
        }
      }

      pill.addEventListener('click', (e) => {
        e.stopPropagation()
        panel.hidden = !panel.hidden
        if (!panel.hidden) void pollHealth()
      })

      panel.addEventListener('change', (e) => {
        const target = e.target
        if (!target || !target.dataset || !target.dataset.pref) return
        const key = target.dataset.pref
        const value = target.type === 'checkbox' ? target.checked : Number.parseFloat(target.value)
        setPrefs({ [key]: value })
        if (key === 'widget') widget.hidden = !value
      })

      panel.addEventListener('click', (e) => {
        const btn = e.target.closest('[data-action]')
        if (!btn) return
        const action = btn.dataset.action
        if (action === 'next-bg') {
          if (typeof onNextBg === 'function') void onNextBg()
        } else if (action === 'glad' || action === 'serious') {
          void sendAsumiEvent({ type: 'pet-state', state: action })
        } else if (action === 'ghost' || action === 'always') {
          void sendAsumiEvent({ type: 'pet-mode', mode: action })
        }
      })

      const onDocClick = (e) => {
        if (!panel.hidden && !panel.contains(e.target) && !pill.contains(e.target)) {
          panel.hidden = true
        }
      }
      document.addEventListener('pointerdown', onDocClick, true)

      let moodTimer = null
      const checkBusy = () => {
        moodTimer = null
        syncTitlebarOverlayInset()
        const stopBtn = document.querySelector(
          'button[aria-label*="Stop"], button[aria-label*="停止"], button[title*="停止"], button[title*="Stop"]'
        )
        const busy = stopBtn !== null && !stopBtn.disabled
        if (busy !== isThinking) {
          isThinking = busy
          renderWhisper()
          if (getPrefs().syncMood && liveState.ok) {
            void sendAsumiEvent({ type: 'pet-state', state: busy ? 'serious' : 'default' })
          }
        }
      }
      const observer = new MutationObserver(() => {
        if (moodTimer !== null) return
        moodTimer = window.setTimeout(checkBusy, 250)
      })
      observer.observe(document.body, { childList: true, subtree: true })

      void pollHealth()
      const pollId = window.setInterval(() => {
        if (!document.hidden) void pollHealth()
      }, HEALTH_POLL_MS)

      return () => {
        window.clearInterval(pollId)
        if (moodTimer !== null) window.clearTimeout(moodTimer)
        observer.disconnect()
        if (layoutResizeObs) layoutResizeObs.disconnect()
        window.removeEventListener('resize', syncTitlebarOverlayInset)
        if (wcoObj && typeof wcoObj.removeEventListener === 'function') {
          wcoObj.removeEventListener('geometrychange', syncTitlebarOverlayInset)
        }
        document.removeEventListener('pointerdown', onDocClick, true)
        pill.remove()
        panel.remove()
        widget.remove()
      }
    }

    return {
      apply(ctx) {
        let prefs = loadPrefs()
        const getPrefs = () => prefs

        ctx.effect(() => {
          const tag = document.createElement('style')
          tag.dataset.plugin = PACKAGE_ID
          tag.textContent = ASUMI_CSS
          document.head.append(tag)
          return () => tag.remove()
        })

        let backdrop = null
        ctx.effect(() => {
          backdrop = mountBackdrop(getPrefs)
          return () => {
            backdrop.dispose()
            backdrop = null
          }
        })

        const setPrefs = (patch) => {
          prefs = { ...prefs, ...patch }
          savePrefs(prefs)
          if (backdrop) backdrop.refresh()
        }

        ctx.effect(() => mountCompanionUI(getPrefs, setPrefs, () => backdrop && backdrop.nextBackground()))

        let disposed = false
        let attempts = 0
        const bindTheme = () => {
          if (disposed) return
          const theme = ctx.get && ctx.get('theme')
          if (theme !== undefined && typeof theme.overrideTokens === 'function') {
            ctx.effect(() => theme.overrideTokens(PACKAGE_ID, ASUMI_TOKENS))
            return
          }
          if (attempts++ >= THEME_BIND_ATTEMPTS) return
          window.setTimeout(bindTheme, THEME_BIND_INTERVAL_MS)
        }

        ctx.effect(() => {
          bindTheme()
          return () => {
            disposed = true
          }
        })
      }
    }
  }
})
