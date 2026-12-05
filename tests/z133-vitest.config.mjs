import { fileURLToPath } from 'node:url';

// Retail simulation #133: the Z refusal said in the store's language.
export default {
  root: fileURLToPath(new URL('../', import.meta.url)),
  cacheDir: '.cache/z133-vitest',
  resolve: {
    alias: {
      '@': fileURLToPath(new URL('../src', import.meta.url)),
      '@renderer': fileURLToPath(new URL('../src/renderer', import.meta.url)),
      '@shared': fileURLToPath(new URL('../src/shared', import.meta.url)),
      '@config': fileURLToPath(new URL('../src/config', import.meta.url)),
      '@services': fileURLToPath(new URL('../src/services', import.meta.url)),
      '@lib': fileURLToPath(new URL('../src/lib', import.meta.url)),
    },
    dedupe: ['libphonenumber-js'],
  },
  test: {
    environment: 'jsdom',
    setupFiles: ['./src/renderer/test/setup.ts'],
    include: [
      'src/lib/__tests__/*.test.ts',
      'src/renderer/components/modals/__tests__/ZReportModal*.test.tsx',
      'src/renderer/components/ui/__tests__/UnsavedCheckout.test.tsx',
      'src/renderer/utils/__tests__/payment-platform-held-localization.test.ts',
    ],
    clearMocks: true,
    restoreMocks: true,
  },
};
