/**
 * Every text the shift window and the Z window ask for exists in all six till languages.
 *
 * Found 20/12/2026: 30 texts of these two windows (the checkout print notices, the staff QR
 * check-in, the checkout of a role without money, "Waiter", "Shortage", the "main till only"
 * notice of the Z) were missing from every language, overlays included, so every till showed
 * the English fallback written in the code. The locale parity check could not see it: it only
 * compares the languages with each other, and all six lacked the same keys.
 *
 * When this fails: add the key to src/locales/overlays/{en,el,de,fr,it,sq}.words-fixes.json.
 */
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';

import { describe, expect, it } from 'vitest';

import { localeBundles } from '../../../../locales/bundles';

const WINDOWS = ['StaffShiftModal.tsx', 'ZReportModal.tsx'];
const LITERAL_KEY = /\bt\(\s*['"`]([a-zA-Z][a-zA-Z0-9_]*(?:\.[a-zA-Z0-9_]+)+)['"`]/g;

function usedKeys(): string[] {
  const keys = new Set<string>();
  for (const file of WINDOWS) {
    const source = readFileSync(resolve(__dirname, '..', file), 'utf8');
    for (const match of source.matchAll(LITERAL_KEY)) {
      keys.add(match[1]);
    }
  }
  return [...keys].sort();
}

function lookup(bundle: unknown, key: string): unknown {
  return key.split('.').reduce<unknown>(
    (node, part) => (node && typeof node === 'object' ? (node as Record<string, unknown>)[part] : undefined),
    bundle,
  );
}

function hasText(bundle: unknown, key: string): boolean {
  if (typeof lookup(bundle, key) === 'string') return true;
  return typeof lookup(bundle, `${key}_one`) === 'string' || typeof lookup(bundle, `${key}_other`) === 'string';
}

describe('shift and Z window words', () => {
  const keys = usedKeys();

  it('reads the texts of both windows', () => {
    expect(keys.length).toBeGreaterThan(300);
    expect(keys).toContain('modals.staffShift.shortage');
    expect(keys).toContain('terminal.messages.zReportMainOnly');
  });

  it.each(Object.keys(localeBundles))('%s has every text the two windows use', (language) => {
    const bundle = localeBundles[language as keyof typeof localeBundles];
    expect(keys.filter((key) => !hasText(bundle, key))).toEqual([]);
  });

  it('keeps the error placeholder of the failed Z print in every language', () => {
    for (const bundle of Object.values(localeBundles)) {
      expect(lookup(bundle, 'modals.zReport.printFailed')).toContain('{{error}}');
    }
  });
});
