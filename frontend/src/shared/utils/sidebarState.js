export const SIDEBAR_COLLAPSED_KEY = "ultraroute.sidebar.collapsed";
export const SIDEBAR_WIDTH_KEY = "ultraroute.sidebar.width";
export const SIDEBAR_MIN_WIDTH = 200;
export const SIDEBAR_MAX_WIDTH = 360;
export const SIDEBAR_DEFAULT_WIDTH = 288;
export const SIDEBAR_COLLAPSED_WIDTH = 64;

export function clampSidebarWidth(value) {
  const num = Number(value);
  if (!Number.isFinite(num)) return SIDEBAR_DEFAULT_WIDTH;
  return Math.max(SIDEBAR_MIN_WIDTH, Math.min(SIDEBAR_MAX_WIDTH, Math.round(num)));
}

export function stepSidebarWidth(currentWidth, delta) {
  return clampSidebarWidth(clampSidebarWidth(currentWidth) + Number(delta || 0));
}

export function readSidebarPreferences(storage) {
  const defaults = {
    collapsed: false,
    width: SIDEBAR_DEFAULT_WIDTH,
  };
  if (!storage || typeof storage.getItem !== "function") {
    return defaults;
  }
  try {
    const rawCollapsed = storage.getItem(SIDEBAR_COLLAPSED_KEY);
    const rawWidth = storage.getItem(SIDEBAR_WIDTH_KEY);
    return {
      collapsed: rawCollapsed === "true",
      width: rawWidth != null ? clampSidebarWidth(rawWidth) : SIDEBAR_DEFAULT_WIDTH,
    };
  } catch {
    return defaults;
  }
}

export function writeSidebarPreferences(storage, { collapsed, width }) {
  if (!storage || typeof storage.setItem !== "function") return;
  try {
    if (typeof collapsed === "boolean") {
      storage.setItem(SIDEBAR_COLLAPSED_KEY, String(collapsed));
    }
    if (width != null) {
      storage.setItem(SIDEBAR_WIDTH_KEY, String(clampSidebarWidth(width)));
    }
  } catch {
    // Ignore storage quota or private-browsing errors
  }
}
