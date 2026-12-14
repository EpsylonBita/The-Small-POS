export interface OpenGlassModal {
  /** The window's `isOpen` prop right now: false while it plays its exit. */
  isOpen: () => boolean;
  backdrop: () => HTMLElement | null;
}

const openModals = new Set<OpenGlassModal>();

/** A mounted glass window; returns its release. */
export function registerOpenGlassModal(entry: OpenGlassModal): () => void {
  openModals.add(entry);
  return () => {
    openModals.delete(entry);
  };
}

/**
 * Called when a window mounts. True when it replaces a window that is closing: that window's
 * backdrop is dropped at once, and the caller shows its own backdrop without the fade-in, so the
 * dimming stays constant. A window opened ON TOP of an open one is not a replacement: its
 * backdrop fades in over the window below as before.
 */
export function takeOverBackdrop(self: OpenGlassModal): boolean {
  let replaced = false;
  for (const other of openModals) {
    if (other === self || other.isOpen()) continue;
    replaced = true;
    const backdrop = other.backdrop();
    if (backdrop) {
      backdrop.style.animation = 'none';
      backdrop.style.opacity = '0';
    }
  }
  return replaced;
}

/** Reset the mounted-window registry between isolated tests. */
export function resetModalOriginForTests(): void {
  openModals.clear();
}
