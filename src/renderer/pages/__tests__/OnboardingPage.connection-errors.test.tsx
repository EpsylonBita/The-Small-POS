import React from 'react';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';

const mocks = vi.hoisted(() => ({
  readText: vi.fn(), webRead: vi.fn(),
  updateCredentials: vi.fn(), sync: vi.fn(), toastError: vi.fn(), toastSuccess: vi.fn(), toastRemove: vi.fn(),
}));
vi.mock('../../../lib', () => ({ isTauri: () => true, getBridge: () => ({
  clipboard: { readText: mocks.readText },
  settings: { updateTerminalCredentials: mocks.updateCredentials },
  terminalConfig: { syncFromAdmin: mocks.sync },
}) }));
vi.mock('../../contexts/i18n-context', async () => {
  const { default: en } = await import('../../../locales/en.json');
  return { useI18n: () => ({
    language: 'en', setLanguage: vi.fn().mockResolvedValue(undefined),
    t: (key: string, options?: { defaultValue?: string }) => key === 'modals.connectionSettings.unsyncedQueue'
      ? en.modals.connectionSettings.unsyncedQueue : options?.defaultValue ?? key,
  }) };
});
vi.mock('../../components/recovery/RecoveryPanel', () => ({ default: () => null }));
vi.mock('react-hot-toast', () => ({
  Toaster: () => null, toast: { error: mocks.toastError, success: mocks.toastSuccess, remove: mocks.toastRemove },
}));

import OnboardingPage from '../OnboardingPage';

beforeEach(() => {
  mocks.webRead.mockReset();
  mocks.readText.mockReset();
  vi.stubGlobal('navigator', Object.create(navigator, {
    clipboard: { value: { readText: mocks.webRead } },
  }));
  mocks.updateCredentials.mockReset().mockResolvedValue({ success: true });
  mocks.sync.mockReset().mockResolvedValue({ success: true });
  mocks.toastError.mockReset();
  mocks.toastRemove.mockReset();
  mocks.toastSuccess.mockReset();
  localStorage.clear();
  vi.spyOn(console, 'error').mockImplementation(() => {});
});
afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

const validCode = btoa(JSON.stringify({ key: 'fixture-api-key', url: 'https://admin.example/api/', tid: 'TEST-TERMINAL' }));

async function openConnection(value = validCode) {
  render(<OnboardingPage />);
  fireEvent.click(screen.getByRole('button', { name: 'English' }));
  const input = await screen.findByRole('textbox');
  fireEvent.change(input, { target: { value } });
  return input;
}

async function submitConnection() {
  const input = await openConnection();
  fireEvent.click(screen.getByRole('button', { name: 'Connect & Sync' }));
  return input;
}

it.each(['credentials', 'sync'])('shows the native string rejection from %s without marking setup complete', async (stage) => {
  const message = 'Terminal not configured: missing terminal_id';
  (stage === 'credentials' ? mocks.updateCredentials : mocks.sync).mockRejectedValue(message);
  await submitConnection();
  await waitFor(() => expect(mocks.toastError).toHaveBeenCalledWith(message));
  expect(screen.getByText(message)).toBeInTheDocument();
  expect(screen.getByRole('button', { name: 'Connect & Sync' })).toBeEnabled();
  expect(localStorage.getItem('pos-terminal-configured')).toBeNull();
  if (stage === 'credentials') expect(mocks.sync).not.toHaveBeenCalled();
});

it.each([
  'UNSYNCED_QUEUE',
  new Error('UNSYNCED_QUEUE'),
  { message: 'UNSYNCED_QUEUE' },
  { code: 'UNSYNCED_QUEUE', message: 'Rebind refused' },
])('explains unsent money instead of a raw code or network retry hint for %j', async (error) => {
  mocks.updateCredentials.mockRejectedValue(error);
  await submitConnection();
  const message = 'This till still has money that was not sent to the server. Sync first, then connect it to the other store.';
  await waitFor(() => expect(mocks.toastError).toHaveBeenCalledWith(message));
  const alert = screen.getByRole('alert');
  expect(alert).toHaveTextContent(message);
  expect(alert).not.toHaveTextContent('UNSYNCED_QUEUE');
  expect(alert).not.toHaveTextContent('Check your internet connection');
  expect(mocks.sync).not.toHaveBeenCalled();
  expect(mocks.toastSuccess).not.toHaveBeenCalled();
  expect(localStorage.getItem('pos-terminal-configured')).toBeNull();
  expect(localStorage.getItem('admin_dashboard_url')).toBeNull();
  expect(screen.getByRole('button', { name: 'Connect & Sync' })).toBeEnabled();
});

it.each(['Network is unavailable', new Error('Network is unavailable')])('preserves a real connection network error: %j', async (error) => {
  mocks.updateCredentials.mockRejectedValue(error);
  await submitConnection();
  await waitFor(() => expect(mocks.toastError).toHaveBeenCalledWith('Network is unavailable'));
  expect(screen.getByRole('alert')).toHaveTextContent('Network is unavailable');
  expect(screen.getByRole('alert')).toHaveTextContent('Check your internet connection');
  expect(mocks.sync).not.toHaveBeenCalled();
});

it('keeps a readable fallback when the native rejection has no message', async () => {
  mocks.updateCredentials.mockRejectedValue(null);
  await submitConnection();
  await waitFor(() => expect(mocks.toastError).toHaveBeenCalledWith('An unexpected error occurred'));
  expect(screen.getByText('An unexpected error occurred')).toBeInTheDocument();
  expect(screen.getByRole('button', { name: 'Connect & Sync' })).toBeEnabled();
});

it('reads natively only on request and previews the origin without needing WebView clipboard permission', async () => {
  const code = btoa(JSON.stringify({ key: 'fixture-api-key', url: 'https://admin.example/private?field=value', tid: 'TEST-TERMINAL' }));
  mocks.readText.mockResolvedValue('  ' + code + '\n');
  const input = await openConnection('');
  expect(mocks.readText).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole('button', { name: 'Paste' }));
  await waitFor(() => expect(input).toHaveValue(code));
  expect(mocks.readText).toHaveBeenCalledTimes(1);
  expect(mocks.webRead).not.toHaveBeenCalled();
  const preview = screen.getByRole('complementary');
  expect(within(preview).getByText('https://admin.example')).toBeInTheDocument();
  expect(preview).toHaveTextContent('TEST-TERMINAL');
  expect(preview.textContent).not.toMatch(/fixture-api-key|private|field=value/);
  expect(mocks.updateCredentials).not.toHaveBeenCalled();
  expect(mocks.sync).not.toHaveBeenCalled();
});

it.each([
  ['Clipboard access denied', 'Windows blocked clipboard access'],
  ['No text on clipboard', 'The clipboard has no text'],
  ['Invalid clipboard text', 'Could not paste.'],
  ['Clipboard payload too large', 'Could not paste.'],
])('explains %s and preserves the previous code without another permission request', async (reason, message) => {
  mocks.readText.mockRejectedValue(reason);
  const input = await openConnection();
  fireEvent.click(screen.getByRole('button', { name: 'Paste' }));
  expect(await screen.findByRole('alert')).toHaveTextContent(message);
  expect(input).toHaveValue(validCode);
  expect(mocks.webRead).not.toHaveBeenCalled();
  expect(mocks.updateCredentials).not.toHaveBeenCalled();
});

it.each(['button', 'input', 'heading'])('accepts the Admin copy-all format via %s, ignoring the redundant secrets', async target => {
  const block = 'Connection String: ' + validCode + '\r\nTerminal ID: old-id\r\nAPI Key: old-key';
  const input = await openConnection('partial');
  if (target === 'button') {
    mocks.readText.mockResolvedValue(block);
    fireEvent.click(screen.getByRole('button', { name: 'Paste' }));
  } else {
    const element = target === 'input' ? input : screen.getByRole('heading');
    fireEvent.paste(element, { clipboardData: { getData: () => block } });
    expect(mocks.readText).not.toHaveBeenCalled();
  }
  await waitFor(() => expect(input).toHaveValue(validCode));
  expect(screen.getByRole('complementary')).toHaveTextContent('TEST-TERMINAL');
  expect(mocks.webRead).not.toHaveBeenCalled();
  expect(mocks.updateCredentials).not.toHaveBeenCalled();
});

it('distinguishes an OS denial from an empty keyboard paste event', async () => {
  mocks.readText.mockRejectedValue('Clipboard access denied');
  const input = await openConnection('');
  fireEvent.paste(input, { clipboardData: { getData: () => '' } });
  expect(await screen.findByRole('alert')).toHaveTextContent('Windows blocked clipboard access');
  expect(mocks.webRead).not.toHaveBeenCalled();
  expect(input).toHaveValue('');
});

it.each(['empty', 'unsupported'])('tries Web Clipboard when native paste is %s', async (reason) => {
  if (reason === 'empty') mocks.readText.mockResolvedValue('');
  else mocks.readText.mockRejectedValue(new Error('Not supported'));
  mocks.webRead.mockResolvedValue(validCode);
  const input = await openConnection('');
  fireEvent.click(screen.getByRole('button', { name: 'Paste' }));
  await waitFor(() => expect(input).toHaveValue(validCode));
  expect(mocks.webRead).toHaveBeenCalledTimes(1);
  expect(mocks.updateCredentials).not.toHaveBeenCalled();
});

it('retains the current code when both clipboard routes fail and suggests manual paste', async () => {
  mocks.readText.mockRejectedValue(new Error('private-error'));
  mocks.webRead.mockRejectedValue(new Error('private-error'));
  const input = await openConnection();
  fireEvent.click(screen.getByRole('button', { name: 'Paste' }));
  expect(await screen.findByRole('alert')).toHaveTextContent('Ctrl+V');
  expect(screen.getByRole('alert')).not.toHaveTextContent('private-error');
  expect(input).toHaveValue(validCode);
  expect(input).toHaveFocus();
  expect(mocks.webRead).toHaveBeenCalledTimes(1);
  expect(mocks.updateCredentials).not.toHaveBeenCalled();
});

it.each(['edit', 'back'])('ignores a late clipboard result after %s', async (action) => {
  let complete!: (text: string) => void;
  mocks.readText.mockReturnValue(new Promise<string>(resolve => { complete = resolve; }));
  const input = await openConnection('initial');
  fireEvent.click(screen.getByRole('button', { name: 'Paste' }));
  expect(screen.getByRole('button', { name: 'Connect & Sync' })).toBeDisabled();
  if (action === 'edit') fireEvent.change(input, { target: { value: 'manual' } });
  else {
    fireEvent.click(screen.getByRole('button', { name: 'Back' }));
    fireEvent.click(screen.getByRole('button', { name: 'English' }));
    await screen.findByRole('textbox');
  }
  await act(async () => { complete(validCode); });
  expect(screen.getByRole('textbox')).toHaveValue(action === 'edit' ? 'manual' : 'initial');
  expect(screen.queryByRole('complementary')).not.toBeInTheDocument();
  expect(mocks.webRead).not.toHaveBeenCalled();
  expect(mocks.updateCredentials).not.toHaveBeenCalled();
});

it('previews the terminal and normalized server before sending any credentials', async () => {
  const input = await openConnection();
  expect(screen.getByRole('heading', { name: 'Connect your terminal' })).toHaveFocus();
  expect(screen.getByLabelText('Connection code')).toBe(input);
  expect(input).toHaveAttribute('aria-invalid', 'false');
  const preview = screen.getByRole('complementary', { name: 'Review your connection' });
  expect(within(preview).getByText('TEST-TERMINAL')).toBeInTheDocument();
  expect(within(preview).getByText('https://admin.example')).toBeInTheDocument();
  expect(preview.textContent).not.toContain('fixture-api-key');
  expect(mocks.updateCredentials).not.toHaveBeenCalled();
  expect(mocks.sync).not.toHaveBeenCalled();
});

it.each([
  ['not-a-code', 'This connection code is incomplete or invalid.'],
  ['a'.repeat(48), 'This looks like an API key.'],
  [btoa(JSON.stringify({ key: 'fixture', url: 'https://admin.example', tid: 123 })), 'This connection code is incomplete or invalid.'],
])('explains invalid input without a preview or native request', async (value, message) => {
  const input = await openConnection(value);
  expect(input).toHaveAttribute('aria-invalid', 'true');
  expect(screen.getByRole('status')).toHaveTextContent(message);
  expect(screen.queryByText('Code ready')).not.toBeInTheDocument();
  fireEvent.submit(input.closest('form')!);
  expect(await screen.findByRole('alert')).toHaveTextContent(message);
  expect(screen.getByRole('alert')).toHaveFocus();
  expect(mocks.updateCredentials).not.toHaveBeenCalled();
});

it.each([
  { success: false, error: 'Terminal access revoked' },
  { success: true, data: { success: false, error: 'Terminal access revoked' } },
  undefined,
  {},
])('requires confirmed settings sync before marking the terminal configured', async (result) => {
  mocks.sync.mockResolvedValue(result);
  await submitConnection();
  await screen.findByRole('alert');
  expect(localStorage.getItem('pos-terminal-configured')).toBeNull();
  expect(localStorage.getItem('admin_dashboard_url')).toBeNull();
  expect(mocks.toastSuccess).not.toHaveBeenCalled();
  expect(screen.getByRole('button', { name: 'Connect & Sync' })).toBeEnabled();
});

it('shows checking and sync progress, rejects duplicate form submissions, then completes', async () => {
  let resolveCredentials!: (value: unknown) => void;
  let resolveSync!: (value: unknown) => void;
  mocks.updateCredentials.mockImplementation(() => new Promise((resolve) => { resolveCredentials = resolve; }));
  mocks.sync.mockImplementation(() => new Promise((resolve) => { resolveSync = resolve; }));
  const input = await submitConnection();
  const form = input.closest('form')!;
  expect(screen.getByRole('status')).toHaveTextContent('Checking connection…');
  expect(input).toBeDisabled();
  fireEvent.submit(form);
  expect(mocks.updateCredentials).toHaveBeenCalledTimes(1);
  expect(mocks.sync).not.toHaveBeenCalled();

  await act(async () => { resolveCredentials({ success: true }); });
  expect(screen.getByRole('status')).toHaveTextContent('Syncing terminal settings…');
  expect(localStorage.getItem('pos-terminal-configured')).toBeNull();
  fireEvent.submit(form);
  expect(mocks.updateCredentials).toHaveBeenCalledTimes(1);
  expect(mocks.sync).toHaveBeenCalledTimes(1);

  await act(async () => { resolveSync({ success: true }); });
  expect(screen.getByRole('heading', { name: 'Your terminal is ready' })).toBeInTheDocument();
  expect(localStorage.getItem('pos-terminal-configured')).toBe('1');
  expect(localStorage.getItem('admin_dashboard_url')).toBe('https://admin.example');
  expect(mocks.toastSuccess).toHaveBeenCalledTimes(1);
  expect(mocks.updateCredentials).toHaveBeenCalledWith(expect.objectContaining({ terminalId: 'TEST-TERMINAL', adminDashboardUrl: 'https://admin.example' }));
});

it('keeps the code after sync failure and permits a successful retry', async () => {
  mocks.sync.mockRejectedValueOnce('Network is unavailable').mockResolvedValueOnce({ success: true });
  const input = await submitConnection();
  expect(await screen.findByRole('alert')).toHaveTextContent('Network is unavailable');
  expect(input).toHaveValue(validCode);
  fireEvent.click(screen.getByRole('button', { name: 'Connect & Sync' }));
  await screen.findByRole('heading', { name: 'Your terminal is ready' });
  expect(mocks.updateCredentials).toHaveBeenCalledTimes(2);
  expect(mocks.sync).toHaveBeenCalledTimes(2);
  expect(localStorage.getItem('pos-terminal-configured')).toBe('1');
});

it('removes only connection errors on Back, including repeated failed attempts', async () => {
  mocks.toastError.mockReturnValueOnce('first').mockReturnValueOnce('second');
  const input = await openConnection('not-a-code');
  fireEvent.submit(input.closest('form')!);
  await screen.findByRole('alert');
  fireEvent.submit(input.closest('form')!);
  expect(mocks.toastRemove).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole('button', { name: 'Back' }));
  expect(mocks.toastRemove.mock.calls).toEqual([['first'], ['second']]);
  expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: 'English' }));
  expect(await screen.findByRole('textbox')).toHaveValue('not-a-code');
  fireEvent.click(screen.getByRole('button', { name: 'Back' }));
  expect(mocks.toastRemove).toHaveBeenCalledTimes(2);
  expect(mocks.updateCredentials).not.toHaveBeenCalled();
});

it('clears a stale error when input changes and preserves input when returning from language selection', async () => {
  mocks.updateCredentials.mockRejectedValue('Connection failed');
  const input = await submitConnection();
  await screen.findByRole('alert');
  fireEvent.change(input, { target: { value: `${validCode} ` } });
  expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: 'Back' }));
  fireEvent.click(screen.getByRole('button', { name: 'English' }));
  expect(await screen.findByLabelText('Connection code')).toHaveValue(`${validCode} `);
});
