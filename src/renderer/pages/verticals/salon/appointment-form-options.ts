import { servicesForStaff, staffCanPerformServices, staffForServices } from '../../../../../../shared/pos/appointments/service-staff-eligibility';

/** A service as the appointment form knows it; `staffIds` empty = everyone (server `not_qualified` rule). */
export interface AppointmentFormService {
  id: string;
  name: string;
  duration: number;
  staffIds?: string[];
}

/** The people the form offers for the chosen service (everyone before a service is chosen). Salon simulation #68. */
export function staffOptionsFor<T extends { id: string }>(staff: readonly T[], services: readonly AppointmentFormService[], serviceId: string): T[] {
  const service = services.find(item => item.id === serviceId);
  return service ? staffForServices(staff, [service]) : [...staff];
}

/** The services the form offers for the chosen person (all of them before a person is chosen). */
export function serviceOptionsFor<S extends AppointmentFormService>(services: readonly S[], staffId: string): S[] {
  return servicesForStaff(services, staffId || null);
}

/** Clears the service when the chosen person cannot perform it. */
export function keepEligibleSelection<T extends { staffId: string; serviceId: string }>(services: readonly AppointmentFormService[], selection: T): T {
  const service = services.find(item => item.id === selection.serviceId);
  if (!selection.staffId || !service || staffCanPerformServices(selection.staffId, [service])) return selection;
  return { ...selection, serviceId: '' };
}

type Translate = (key: string, fallback?: string) => string;

/** The receptionist's sentence for an availability refusal, chosen by the server's reason code. */
export function appointmentUnavailableMessage(reasonCode: string | null | undefined, t: Translate): string {
  switch (reasonCode) {
    case 'off_shift':
    case 'outside_opening_hours':
      return t('appointments.workflow.notScheduled', 'No synced work shift covers this time. Add or adjust the staff schedule and wait for it to sync.');
    case 'on_break':
      return t('appointments.workflow.onBreak', 'This staff member is on a break at that time. Choose another time.');
    case 'past':
      return t('appointments.workflow.pastSlot', 'Choose a future time.');
    case 'appointment_conflict':
      return t('appointments.workflow.slotTaken', 'That time is already booked for this staff member. Choose another time.');
    case 'not_qualified':
      return t('appointments.workflow.notQualified', 'This staff member does not perform this service.');
    default:
      return t('appointments.workflow.unavailable', 'Unavailable');
  }
}
