export function openedBySupport(shift?: { notes?: string | null } | null): boolean {
  return typeof shift?.notes === 'string' && shift.notes.includes('[OPENED_BY_SUPPORT]');
}

type Operator = { staffId?: string | null; signedInAt?: string } | null | undefined;
type ActorShift = { staff_id?: string | null; notes?: string | null; check_in_time?: string | null } | null | undefined;

export function operatorSignedInForShift(staff: Operator, shift: ActorShift): boolean {
  if (!staff?.staffId || staff.staffId !== shift?.staff_id || !staff.signedInAt || !shift?.check_in_time) {
    return false;
  }
  return Date.parse(staff.signedInAt) >= Date.parse(shift.check_in_time);
}

/** Acting identity lends authority. The Staff check-in PIN can name the person on a marked shift. */
export function actingStaffId(
  staff?: Operator,
  activeShift?: ActorShift,
  unmarkedStaffId = staff?.staffId ?? activeShift?.staff_id ?? null,
): string | null {
  if (!openedBySupport(activeShift)) return unmarkedStaffId;
  const staffId = staff?.staffId ?? null;
  if (staffId === 'admin-user' || staffId === 'staff-user' || staffId === 'local-simple-pin') return null;
  return staffId !== activeShift?.staff_id || operatorSignedInForShift(staff, activeShift)
    ? staffId
    : null;
}
