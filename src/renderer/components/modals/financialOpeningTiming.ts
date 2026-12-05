/**
 * Salon #90 (30/11/2026): how long a pending gift-card cashier opening, authorized and on its way, is given to be
 * confirmed by the sync that native begin schedules, before the shift window says it is pending; polled every
 * FINANCIAL_OPENING_CONFIRM_POLL_MS. Kept out of the component file so it stays a components-only module.
 */
export const FINANCIAL_OPENING_CONFIRM_WAIT_MS = 8000;
export const FINANCIAL_OPENING_CONFIRM_POLL_MS = 400;
