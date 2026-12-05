/**
 * Salon simulation #68 (28/11/2026): «Νέο ραντεβού» offered every staff member and every service, so
 * the barber could be given a hair colour and the slot grid blamed the schedule.
 */
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import { serviceOptionsFor, staffOptionsFor, keepEligibleSelection } from '../appointment-form-options';

const staff = [{ id: 'athina', name: 'Αθηνά' }, { id: 'giorgos', name: 'Γιώργος' }, { id: 'kostas', name: 'Κώστας' }];
const services = [
  { id: 'men', name: 'Ανδρικό κούρεμα', duration: 30, staffIds: ['giorgos', 'athina'] },
  { id: 'colour', name: 'Βαφή ρίζας', duration: 60, staffIds: ['dimitra'] },
  { id: 'care', name: 'Θεραπεία μαλλιών', duration: 20, staffIds: [] },
];

describe('new appointment options', () => {
  it('offers the barber only the services he performs, and those open to everyone', () => {
    expect(serviceOptionsFor(services, 'giorgos').map(s => s.id)).toEqual(['men', 'care']);
    expect(serviceOptionsFor(services, '').map(s => s.id)).toEqual(['men', 'colour', 'care']);
  });
  it('offers for a service only the people who perform it', () => {
    expect(staffOptionsFor(staff, services, 'men').map(s => s.id)).toEqual(['athina', 'giorgos']);
    expect(staffOptionsFor(staff, services, 'care').map(s => s.id)).toEqual(['athina', 'giorgos', 'kostas']);
  });
  it('drops a chosen service the newly chosen person cannot perform', () => {
    expect(keepEligibleSelection(services, { staffId: 'giorgos', serviceId: 'colour' })).toEqual({ staffId: 'giorgos', serviceId: '' });
    expect(keepEligibleSelection(services, { staffId: 'giorgos', serviceId: 'men' })).toEqual({ staffId: 'giorgos', serviceId: 'men' });
  });
  it('is what the «Νέο ραντεβού» window uses for both lists', () => {
    const source = readFileSync(join(__dirname, '..', 'AppointmentsView.tsx'), 'utf8');
    expect(source).toMatch(/options=\{staffOptionsFor\(/);
    expect(source).toMatch(/options=\{serviceOptionsFor\(/);
  });
});
