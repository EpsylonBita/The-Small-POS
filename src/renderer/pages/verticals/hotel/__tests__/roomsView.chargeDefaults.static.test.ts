/**
 * Hotel simulation #55 (28/11/2026): «Add charge» on a room started with the English
 * description «Room 101 charge», which went onto the guest's bill whenever the cashier
 * kept it, and its fields carried lucide's Receipt icon, whose glyph is a «$», in a euro
 * store (like #52). Android starts with an empty description; so does the till now.
 */
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { describe, expect, it } from 'vitest';

const source = readFileSync(path.resolve(__dirname, '../RoomsView.tsx'), 'utf8');

describe('RoomsView add-charge defaults', () => {
  it('starts the charge description empty, never with English text', () => {
    expect(source).not.toMatch(/description:\s*`Room \$\{/);
    expect(source).toMatch(/description:\s*'',/);
  });

  it('uses no dollar-sign icon on the room screens', () => {
    expect(source).not.toMatch(/<Receipt\s/);
    expect(source).not.toMatch(/<DollarSign\s/);
  });
});
