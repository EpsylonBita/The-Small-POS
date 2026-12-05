import { describe, expect, it } from 'vitest';
import { localeBundles } from '../../../locales/bundles';
import { translateStaffDirectoryRoleName } from '../role-labels';

const greek = localeBundles.el.common as { roleNames: Record<string, string> };
const t = (key: string) => greek.roleNames[key.replace('common.roleNames.', '')] ?? key;

describe('staff directory role labels', () => {
  it('translates a retail catalogue role by stable key', () => {
    expect(translateStaffDirectoryRoleName(t, 'sales_associate', 'Sales Associate')).toBe('Πωλητής');
    expect(translateStaffDirectoryRoleName(t, 'sales_associate')).toBe('Πωλητής');
  });

  it('preserves the custom display name when the server sends the same catalogue base key', () => {
    expect(translateStaffDirectoryRoleName(t, 'sales_associate', 'VIP_Store Host')).toBe('VIP_Store Host');
  });

  it('uses role provenance when a business chooses the same name as the catalogue', () => {
    expect(translateStaffDirectoryRoleName(t, 'cashier', 'Cashier', false)).toBe('Ταμίας');
    expect(translateStaffDirectoryRoleName(t, 'cashier', 'Cashier', true)).toBe('Cashier');
    expect(translateStaffDirectoryRoleName(t, 'cashier', '  Front Desk Cashier  ', true)).toBe('  Front Desk Cashier  ');
    expect(translateStaffDirectoryRoleName(t, 'cashier', 'Cashier', null)).toBe('Cashier');
  });

  it('supplies the retail catalogue keys in all desktop languages', () => {
    const keys = ['sales_associate', 'stock_clerk', 'visual_merchandiser', 'inventory_specialist',
      'receiving_clerk', 'loss_prevention', 'personal_shopper', 'assistant_manager', 'supervisor', 'team_lead'];
    for (const bundle of Object.values(localeBundles)) {
      const common = bundle.common as { roleNames: Record<string, string> };
      for (const key of keys) expect(common.roleNames[key]).toBeTruthy();
    }
  });
});
