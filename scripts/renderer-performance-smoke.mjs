#!/usr/bin/env node
// Run after a Vite production build. The monorepo root provides @playwright/test.
// No backend, Tauri identity, persistent browser profile or real PIN is used.
import assert from 'node:assert/strict';
import { realpath, stat } from 'node:fs/promises';
import { dirname, join, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import { chromium } from '@playwright/test';

const root = await realpath(process.argv[2] ?? join(dirname(fileURLToPath(import.meta.url)), '../dist'));
assert.ok((await stat(join(root, 'index.html'))).isFile(), 'Build the desktop renderer first');
const origin = 'https://pos.test';
const browser = await chromium.launch({ headless: true });

async function sample(language, suffix = '', display = '') {
  const context = await browser.newContext({
    viewport: { width: 1366, height: 768 }, locale: language, serviceWorkers: 'block',
  });
  try {
    const page = await context.newPage();
    const errors = [];
    const scripts = new Map();
    page.on('pageerror', error => errors.push(error.message));
    await context.route('**/*', async route => {
      const url = new URL(route.request().url());
      if (url.origin !== origin) return route.abort();
      const requestPath = url.pathname === '/' ? '/index.html' : url.pathname;
      const file = await realpath(resolve(root, '.' + decodeURIComponent(requestPath))).catch(() => null);
      if (!file?.startsWith(root + sep)) return route.abort();
      const info = await stat(file);
      if (!info.isFile()) return route.abort();
      if (file.endsWith('.js')) scripts.set(requestPath, info.size);
      return route.fulfill({ path: file });
    });
    await page.addInitScript(lang => {
      localStorage.setItem('language', lang);
      localStorage.setItem('pos-theme', 'light');
    }, language);
    await page.goto(origin + '/' + suffix, { waitUntil: 'domcontentloaded' });
    if (display) {
      // With no POS snapshot both external windows are black and idle.
      await page.locator('#root .h-screen.bg-black:not([aria-busy])').first().waitFor();
      assert.ok([...scripts.keys()].some(path => path.includes('/' + display + '-')), display);
      assert.ok(![...scripts.keys()].some(path => path.includes('/App-')), 'Loaded the cashier app in a display');
      assert.equal(await page.locator('.pos-login-card').count(), 0);
    } else {
      const card = page.locator('.pos-login-card');
      await card.waitFor();
      const keys = card.locator('.pos-login-keypad > button');
      assert.equal(await keys.count(), 12);
      await page.evaluate(() => document.fonts.ready.then(() => true));
      for (const [width, height] of [[1024, 600], [1280, 720], [1366, 768]]) {
        await page.setViewportSize({ width, height });
        for (const dark of [true, false]) {
          await page.emulateMedia({ reducedMotion: dark ? 'reduce' : 'no-preference' });
          const toggle = page.locator('button.pos-theme-orb');
          // App theme cycles light -> auto -> dark -> light. Auto depends on local time.
          for (let step = 0; step < 3; step++) {
            const mode = await page.evaluate(() => localStorage.getItem('pos-theme'));
            if (mode === (dark ? 'dark' : 'light')) break;
            await toggle.click();
          }
          await page.waitForFunction(wantDark => document.documentElement.classList.contains('dark') === wantDark, dark);
          await page.waitForFunction(() => document.documentElement.lang.split('-')[0] === window.localStorage.getItem('language')?.split('-')[0]);
          // Dark -> light runs with motion enabled. Check the actual composited glass
          // during the wave, before the temporary snapshots have disappeared.
          if (language === 'el' && width === 1280 && !dark) {
            const corners = await page.waitForFunction(() => {
              const root = document.documentElement;
              if (!root.hasAttribute('data-pos-paint')) return false;
              const group = getComputedStyle(root, '::view-transition-group(pos-paint-panel)');
              if (!parseFloat(group.width)) return false;
              const card = document.querySelector('.pos-login-card');
              const frame = getComputedStyle(card.parentElement);
              return {
                live: frame.borderRadius,
                snapshot: group.borderRadius,
                frameStable: frame.viewTransitionName === 'none' && frame.boxShadow !== 'none',
                cleanGroup: group.backdropFilter === 'none' && group.boxShadow === 'none',
              };
            }, undefined, { timeout: 5000 });
            const { live, snapshot, frameStable, cleanGroup } = await corners.jsonValue();
            assert.ok(parseFloat(live) > 0 && snapshot === live, 'Theme change must keep the rounded PIN card');
            assert.ok(frameStable && cleanGroup, 'The glass and shadow must stay outside the moving mask');
          }
          const logoBox = await page.locator('.pos-login-logo-frame [data-login-logo]').boundingBox();
          assert.ok(logoBox && logoBox.y >= 0, language + ' logo outside ' + height);
          const box = await card.boundingBox();
          assert.ok(box && box.y >= 0 && box.y + box.height <= height, language + ' ' + height + ' ' + JSON.stringify(box));
          assert.equal(logoBox.width, 112);
          assert.equal(logoBox.height, logoBox.width);
          assert.ok(Math.abs(logoBox.y + logoBox.height / 2 - box.y) <= 1, 'Logo must straddle the top rim');
          assert.ok(Math.abs(logoBox.x + logoBox.width / 2 - box.x - box.width / 2) <= 1, 'Logo must stay centered');
          const headingBox = await card.locator('h1').boundingBox();
          assert.ok(headingBox && headingBox.y >= logoBox.y + logoBox.height, 'Title must clear the logo');
          assert.ok(await keys.evaluateAll(buttons => buttons.every(button =>
            button.offsetHeight >= 44 && button.scrollWidth <= button.clientWidth + 1)));
          await keys.nth(0).click();
          await keys.nth(1).click();
          assert.equal(await card.getByTestId('login-pin-dots').locator('span.bg-current').count(), 2);
          await keys.nth(9).click();
          assert.equal(await card.getByTestId('login-pin-dots').locator('span.bg-current').count(), 0);
          if (dark) {
            await page.waitForFunction(() => !document.getAnimations().some(a =>
              a.effect?.getTiming().iterations === Infinity));
          }
        }
      }
      // Catch delayed native-only calls leaking into the browser preview.
      if (language === 'el') await page.waitForTimeout(5500);
    }
    assert.deepEqual(errors, []);
    console.log(JSON.stringify({ language, window: display || 'login', files: scripts.size,
      jsBytes: [...scripts.values()].reduce((sum, size) => sum + size, 0) }));
  } finally {
    await context.close();
  }
}

try {
  for (const lang of ['en', 'el', 'fr', 'de', 'it', 'sq']) await sample(lang);
  await sample('fr', '?externalDisplay=customer_display', 'CustomerDisplayPage');
  await sample('el', '?externalDisplay=kitchen_display', 'KitchenDisplayPage');
  await sample('el', '#/?externalDisplay=kds', 'KitchenDisplayPage');
  await sample('en', '#/?externalDisplay=customer', 'CustomerDisplayPage');
} finally {
  await browser.close();
}
