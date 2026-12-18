import { describe, expect, it } from 'vitest';
import { filterStaff, staffInitials } from '../../../../../../shared/pos/staff-picker';

describe('local staff picker', () => {
  const team = [
    { name: 'Άννα Νικολάου', roles: ['Σερβιτόρος', 'Ταμίας'], id: 'private-a' },
    { name: 'Éric Martin', roles: ['Cuisinier'], id: 'private-b' },
  ];
  const filter = (input: string) => filterStaff(team, input, member => member.roles);

  it('matches names and display roles in any order, with accents, spaces and Greek final sigma', () => {
    expect(filter('  ΤΑΜΙΑΣ  αννα ')).toEqual([team[0]]);
    expect(filter('σερβιτοροσ')).toEqual([team[0]]);
    expect(filter('martin eric')).toEqual([team[1]]);
    expect(filter('private-a')).toEqual([]);
    expect(filter('  ')).toBe(team);
  });

  it('shows initials from the first and last words without inventing a surname', () => {
    expect(staffInitials('  Άννα Μαρία  Νικολάου ')).toBe('ΆΝ');
    expect(staffInitials('alex')).toBe('A');
    expect(staffInitials('   ')).toBe('·');
  });
});
