// Use the modal glass with a denser tint so text stays legible over busy screens.
export const TOAST_OPTIONS = {
  duration: 3000,
  style: {
    background: 'var(--modal-glass-sheen), var(--toast-glass)',
    color: 'var(--modal-c-content)',
    border: '1px solid var(--modal-glass-border)',
    borderRadius: '26px',
    minHeight: '48px',
    padding: '8px 14px',
    overflowWrap: 'anywhere',
    boxShadow: 'var(--toast-glass-shadow)',
    backdropFilter: 'var(--modal-glass-filter)',
    WebkitBackdropFilter: 'var(--modal-glass-filter)',
  },
  success: { iconTheme: { primary: '#10B981', secondary: 'white' } },
  error: { iconTheme: { primary: '#EF4444', secondary: 'white' } },
} as const;
