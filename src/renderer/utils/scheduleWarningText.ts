/**
 * Salon #84 (founder 29/11/2026: «Προειδοποίηση»): the till's words for a schedule warning the server returned —
 * in the slot list (`scheduleSlots` of /api/pos/staff-schedule/check) or in a SCHEDULE_CONFIRMATION_REQUIRED
 * refusal. Times are the store's clock, as the server sent them; the person's name as stored, without an article.
 * Same wording as the admin and the Android till.
 */
export const SCHEDULE_WARNING_KINDS = [
  'on_break',
  'outside_shift',
  'no_shift',
  'shift_cancelled',
  'outside_opening_hours',
  'store_closed',
] as const;

export interface ScheduleWarningView {
  kind: string;
  staffName?: string;
  date?: string;
  start?: string;
  end?: string;
  from?: string | null;
  to?: string | null;
  note?: string | null;
}

export const SCHEDULE_CONFIRMATION_REQUIRED = 'SCHEDULE_CONFIRMATION_REQUIRED';
/** Availability reasons that are the schedule's (confirmable), not hard refusals. */
export const SCHEDULE_REASON_CODES: ReadonlySet<string> = new Set(['on_break', 'off_shift', 'outside_opening_hours']);

type Translate = (key: string, options?: Record<string, unknown>) => string;

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;
/** Who confirmed, for the server; a local-only staff id (a simple-PIN session) is sent as unknown, never refused. */
export const scheduleConfirmerId = (staffId: string | null | undefined): string | null =>
  staffId && UUID.test(staffId) ? staffId : null;

/** «2026-12-01» → «01/12». */
export const shortDate = (date?: string): string =>
  date && /^\d{4}-\d{2}-\d{2}$/.test(date) ? `${date.slice(8, 10)}/${date.slice(5, 7)}` : date ?? '';

export function scheduleWarningText(t: Translate, warning: ScheduleWarningView): string {
  const kind = (SCHEDULE_WARNING_KINDS as readonly string[]).includes(warning.kind) ? warning.kind : 'no_shift';
  const text = t(`appointments.scheduleWarning.kinds.${kind}`, {
    staff: warning.staffName ?? '',
    date: shortDate(warning.date),
    from: warning.from ?? '',
    to: warning.to ?? '',
  });
  return warning.note ? `${text} (${warning.note})` : text;
}

/** The warnings of a refusal body (`warnings` or `details.warnings`), when it is the confirmation request. */
export function scheduleWarningsOfBody(code: string | undefined, body: unknown): ScheduleWarningView[] | null {
  if (code !== SCHEDULE_CONFIRMATION_REQUIRED) return null;
  const source = body as { warnings?: unknown; details?: { warnings?: unknown } } | null | undefined;
  const warnings = source?.warnings ?? source?.details?.warnings;
  return Array.isArray(warnings) ? (warnings as ScheduleWarningView[]) : [];
}
