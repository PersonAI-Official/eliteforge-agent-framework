.tron-cap-__PACK_SLUG__-page {
  max-width: 720px;
  margin: 8vh auto;
  padding: 32px;
  color: var(--color-text-primary, #222);
  font-family: system-ui, sans-serif;
}

.tron-cap-__PACK_SLUG__-eyebrow {
  margin: 0;
  font-size: 12px;
  letter-spacing: .08em;
  color: var(--color-text-secondary, #888);
}

.tron-cap-__PACK_SLUG__-page h1 {
  font-size: clamp(28px, 5vw, 48px);
  line-height: 1.2;
  margin-block: 24px 16px;
}

.tron-cap-__PACK_SLUG__-page p { line-height: 1.7; }

.tron-cap-__PACK_SLUG__-actions { display: flex; flex-wrap: wrap; gap: 12px; margin-top: 24px; }

.tron-cap-__PACK_SLUG__-page button,
.tron-cap-__PACK_SLUG__-topbar {
  padding: 10px 18px;
  font: inherit;
  cursor: pointer;
  color: inherit;
  background: transparent;
  border: 1px solid currentColor;
  border-radius: 8px;
}

.tron-cap-__PACK_SLUG__-page button:disabled { cursor: progress; opacity: .6; }

.tron-cap-__PACK_SLUG__-page button:focus-visible,
.tron-cap-__PACK_SLUG__-topbar:focus-visible {
  outline: 3px solid var(--color-primary, #4466cc);
  outline-offset: 4px;
}

.tron-cap-__PACK_SLUG__-result {
  margin-top: 20px;
  padding: 14px 16px;
  overflow: auto;
  font-size: 12px;
  line-height: 1.6;
  border-radius: 8px;
  background: var(--color-bg-secondary, rgba(127, 127, 127, .12));
}

.tron-cap-__PACK_SLUG__-context {
  margin-top: 40px;
  font-size: 12px;
  color: var(--color-text-secondary, #888);
}
