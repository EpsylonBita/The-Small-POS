import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { ReactElement, ReactNode } from 'react'
import en from '../../../../locales/en.json'
import el from '../../../../locales/el.json'
import de from '../../../../locales/de.json'
import fr from '../../../../locales/fr.json'
import itLocale from '../../../../locales/it.json'
import sq from '../../../../locales/sq.json'

const scope = { organizationId: 'org-a', branchId: 'branch-a', terminalId: 'till-a' }
const token = '11111111-1111-4111-8111-111111111111'
const messageId = '22222222-2222-4222-8222-222222222222'
const orderId = '33333333-3333-4333-8333-333333333333'
const sessionId = '44444444-4444-4444-8444-444444444444'
const staffId = '55555555-5555-4555-8555-555555555555'
const mocks = vi.hoisted(() => ({
  invoke: vi.fn<(command: string, args?: unknown) => Promise<unknown>>(),
  getById: vi.fn<(id: string) => Promise<unknown>>(),
  getSession: vi.fn<() => unknown>(),
  openOrder: vi.fn<(id: string) => void>(),
  locked: false,
  assignment: null as string | null,
  revoke: vi.fn(),
  staff: { staffId: '55555555-5555-4555-8555-555555555555', organizationId: 'org-a', branchId: 'branch-a', terminalId: 'till-a' },
  listeners: new Map<string, (data?: unknown) => void>(),
}))

vi.mock('../../../../lib', () => ({
  getBridge: () => ({ invoke: mocks.invoke, orders: { getById: mocks.getById } }),
  onEvent: (event: string, callback: (data?: unknown) => void) => mocks.listeners.set(event, callback),
  offEvent: (event: string) => mocks.listeners.delete(event),
}))
vi.mock('../../../services/store-acquisitions', () => ({
  currentAiReceptionistAssignment: () => mocks.assignment,
  useAiReceptionistAssignment: () => mocks.assignment,
  revokeAiReceptionist: () => { mocks.assignment = null; mocks.revoke() },
}))
vi.mock('../../../services/terminal-credentials', () => ({ getCachedTerminalCredentials: () => scope }))
vi.mock('../../../contexts/cashier-gate-context', () => ({ useCashierOperationsLocked: () => mocks.locked }))
vi.mock('../../../contexts/shift-context', () => ({ useShift: () => ({ staff: mocks.staff, activeShift: { id: 'shift-a' } }) }))
vi.mock('../../../lib/secure-session-cache', () => ({ getSecureSessionSync: mocks.getSession }))
vi.mock('../../../services/OrderSyncNoticeStore', () => ({ openOrderNotice: mocks.openOrder }))
vi.mock('../../ui/pos-glass-components', () => ({
  LiquidGlassModal: ({ title, children }: { title: string; children: ReactNode }) =>
    <section role="dialog" aria-label={title}>{children}</section>,
}))
vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    i18n: { language: 'en' },
    t: (key: string, params?: { count: number }) => {
      const path = key === 'aiReceptionist.notice' ? `${key}_${params?.count === 1 ? 'one' : 'other'}` : key
      const text = path.split('.').reduce<unknown>((value, part) => (value as Record<string, unknown>)?.[part], en)
      return String(text ?? key).replace('{{count}}', String(params?.count))
    },
  }),
}))

import { AiReceptionistHeaderEntry, AiReceptionistInboxHost } from '../AiReceptionistInboxHost'

const message = {
  id: messageId, created_at: '2026-11-24T15:30:00Z', caller_name: 'Example Caller',
  callback_number: '+302100000000', reason: 'Please call back', kind: 'late_order',
  urgency: 'urgent', status: 'new', language: 'fr', related_order_id: orderId,
}
const handled = { ...message, id: sessionId, caller_name: 'Handled Caller', status: 'handled', related_order_id: undefined }

function Surface(): ReactElement {
  return <><AiReceptionistHeaderEntry /><AiReceptionistInboxHost enabled /></>
}

async function openInbox(): Promise<HTMLElement> {
  fireEvent.click(await screen.findByRole('button', { name: 'AI Receptionist (1)' }))
  return screen.findByRole('dialog')
}

beforeEach(() => {
  // The list names the day of a message that is not from the branch's
  // current day, so the tests fix "now": 18:00 in Athens on 24/11/2026.
  vi.useFakeTimers({ toFake: ['Date'] })
  vi.setSystemTime(new Date('2026-11-24T16:00:00Z'))
  mocks.locked = false
  mocks.assignment = token
  mocks.revoke.mockReset()
  mocks.invoke.mockReset()
  mocks.getById.mockReset()
  mocks.openOrder.mockReset()
  mocks.getSession.mockReset().mockReturnValue({ ...scope, staffId, sessionId })
  mocks.invoke.mockImplementation(async (command, raw) => {
    const args = raw as { method?: string; token?: string; snapshot?: unknown; headers?: Record<string, string> } | undefined
    if (command === 'ai_receptionist_state' && !args) {
      return { ...scope, timeZone: 'Europe/Athens', language: 'el',
        mark: { active: true, inboxRevision: 3, token } }
    }
    if (command === 'ai_receptionist_state') return args?.snapshot ? true : null
    if (args?.method === 'POST') {
      if (!args.headers) return { success: false, code: 'AI_RECEPTIONIST_STAFF_SESSION_REQUIRED' }
      return { success: true, source: 'remote', data: { success: true, id: messageId, status: 'handled' } }
    }
    return { success: true, source: 'remote', data: { success: true, inbox_revision: 3, messages: [message, handled] } }
  })
})

afterEach(() => {
  cleanup()
  vi.useRealTimers()
})

describe('AI Receptionist till surface', () => {
  it('registers no inbox transport and reads no caller data without a fresh assignment', async () => {
    mocks.assignment = null
    const view = render(<Surface />)
    await act(async () => {
      window.dispatchEvent(new Event('focus'))
      window.dispatchEvent(new Event('online'))
      mocks.listeners.get('ai-receptionist-updated')?.()
    })
    expect(mocks.listeners.has('ai-receptionist-updated')).toBe(false)
    expect(mocks.invoke).not.toHaveBeenCalled()
    expect(screen.queryByRole('button')).toBeNull()
    mocks.assignment = token
    view.rerender(<Surface />)
    await openInbox()
    mocks.assignment = null
    view.rerender(<Surface />)
    expect(screen.queryByRole('dialog')).toBeNull()
    expect(screen.queryByRole('button')).toBeNull()
    expect(screen.queryByRole('status')).toBeNull()
    expect(mocks.listeners.has('ai-receptionist-updated')).toBe(false)
  })

  it.each([
    { ...scope, mark: { active: false, inboxRevision: 2, token } },
    { ...scope, mark: { active: true, inboxRevision: 2, token: sessionId } },
    { ...scope, terminalId: 'other', mark: { active: true, inboxRevision: 2, token } },
  ])('rejects an inactive, stale or foreign native binding', async value => {
    mocks.invoke.mockResolvedValueOnce({ ...value, timeZone: 'Europe/Athens', language: 'el' })
    render(<Surface />)
    await waitFor(() => expect(mocks.revoke).toHaveBeenCalledTimes(1))
    expect(mocks.invoke).toHaveBeenCalledExactlyOnceWith('ai_receptionist_state')
    expect(screen.queryByRole('button')).toBeNull()
  })

  it('reads the retained mark on mount, gates the header and notice, and hides the open list upon lock', async () => {
    mocks.locked = true
    const view = render(<Surface />)
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('ai_receptionist_request', expect.objectContaining({ method: 'GET' })))
    expect(screen.queryByRole('button')).toBeNull()
    expect(screen.queryByRole('status')).toBeNull()
    mocks.locked = false
    view.rerender(<Surface />)
    const dialog = await openInbox()
    expect(within(dialog).getByText('Example Caller')).toBeTruthy()
    expect(within(dialog).getAllByText('Please call back')).toHaveLength(2)
    expect(within(dialog).getAllByText('French')).toHaveLength(2)
    expect(within(dialog).getAllByText('17:30')).toHaveLength(2)
    expect(await screen.findByText('New phone message')).toBeTruthy()
    expect(screen.getByText('New phone message').textContent).toBe('New phone message')
    mocks.locked = true
    view.rerender(<Surface />)
    expect(screen.queryByRole('dialog')).toBeNull()
    expect(screen.queryByRole('button')).toBeNull()
    expect(screen.queryByRole('status')).toBeNull()
  })

  it('names the urgency only when urgent, the kind only when it says something, and the day of an earlier message', async () => {
    const second = {
      ...message, id: '66666666-6666-4666-8666-666666666666', caller_name: 'Second Caller',
      urgency: 'normal', kind: 'general', language: 'el', related_order_id: undefined,
    }
    const earlier = { ...second, id: '77777777-7777-4777-8777-777777777777', caller_name: 'Earlier Caller', created_at: '2026-11-22T19:10:00Z' }
    const base = mocks.invoke.getMockImplementation()!
    mocks.invoke.mockImplementation(async (command, raw) => {
      const args = raw as { method?: string } | undefined
      if (command === 'ai_receptionist_request' && args?.method === 'GET') {
        return { success: true, source: 'remote', data: { success: true, inbox_revision: 3, messages: [message, second, earlier] } }
      }
      return base(command, raw)
    })
    render(<Surface />)
    fireEvent.click(await screen.findByRole('button', { name: 'AI Receptionist (3)' }))
    const dialog = await screen.findByRole('dialog')
    const row = (caller: string): HTMLElement => within(dialog).getByText(caller).closest('li') as HTMLElement
    // The urgent late order keeps both words.
    expect(within(row('Example Caller')).getByText('Urgent')).toBeTruthy()
    expect(row('Example Caller').textContent).toContain('Late order')
    // A routine, general message has no filler word and no leftover key.
    expect(row('Second Caller').textContent).not.toMatch(/Routine|General|Urgent|aiReceptionist\./)
    // Today's row shows hours and minutes on 24 hours; an earlier day is named.
    expect(row('Second Caller').querySelector('time')?.textContent).toMatch(/^\d{2}:\d{2}$/)
    expect(row('Earlier Caller').querySelector('time')?.textContent).toMatch(/^[A-Za-z]{3} \d{1,2} · \d{2}:\d{2}$/)
  })

  it('closes the inbox and routes the number through existing customer search', async () => {
    const navigate = vi.fn<(event: Event) => void>()
    window.addEventListener('pos:navigate-view', navigate)
    try {
      render(<Surface />)
      const dialog = await openInbox()
      fireEvent.click(within(dialog).getAllByRole('button', { name: 'Find customer' })[0])
      expect(screen.queryByRole('dialog')).toBeNull()
      expect(navigate).toHaveBeenCalledWith(expect.objectContaining({ detail: { view: 'users', customerSearch: '2100000000' } }))
    } finally {
      window.removeEventListener('pos:navigate-view', navigate)
    }
  })

  it('keeps an unavailable or foreign order inline and opens the local order through the notice path', async () => {
    mocks.getById.mockResolvedValueOnce(null)
      .mockResolvedValueOnce({ id: 'other-order', branchId: 'branch-b' })
      .mockResolvedValueOnce({ id: 'local-order', branchId: scope.branchId })
    render(<Surface />)
    const dialog = await openInbox()
    const button = within(dialog).getByRole('button', { name: 'Open order' })
    fireEvent.click(button)
    expect(await within(dialog).findByText('This till doesn’t have that order.')).toBeTruthy()
    fireEvent.click(button)
    expect(await within(dialog).findByText('This till doesn’t have that order.')).toBeTruthy()
    expect(mocks.openOrder).not.toHaveBeenCalled()
    fireEvent.click(button)
    await waitFor(() => expect(mocks.openOrder).toHaveBeenCalledWith('local-order'))
    expect(screen.queryByRole('dialog')).toBeNull()
    expect(mocks.getById).toHaveBeenCalledWith(orderId)
  })

  it('keeps the staff-session refusal inline, retries bodyless, and clears the count on success', async () => {
    mocks.getSession.mockReturnValueOnce(null)
    render(<Surface />)
    const dialog = await openInbox()
    fireEvent.click(within(dialog).getByRole('button', { name: 'Mark handled' }))
    expect(await within(dialog).findByText('Sign in on this till with your staff PIN, then try again.')).toBeTruthy()
    expect(mocks.invoke).toHaveBeenLastCalledWith('ai_receptionist_request', {
      token, method: 'POST', staffId, path: `/api/pos/ai-receptionist/messages/${messageId}/handled`,
    })
    fireEvent.click(within(dialog).getByRole('button', { name: 'Try marking handled again' }))
    await waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith('ai_receptionist_request', {
      token, method: 'POST', staffId, path: `/api/pos/ai-receptionist/messages/${messageId}/handled`,
      headers: { 'x-staff-session-id': sessionId },
    }))
    expect(await screen.findByRole('button', { name: 'AI Receptionist (0)' })).toBeTruthy()
    expect(within(dialog).getAllByText('Handled')).toHaveLength(2)
  })

  it('shows the title without a count and marks the saved copy stale when offline', async () => {
    let loadSaved!: (value: unknown) => void
    const saved = new Promise<unknown>(resolve => { loadSaved = resolve })
    mocks.invoke.mockResolvedValueOnce({ ...scope, timeZone: 'Europe/Athens', language: 'el',
      mark: { active: true, inboxRevision: 3, token } })
      .mockReturnValueOnce(saved)
    render(<Surface />)
    await act(async () => { mocks.listeners.get('network:status')?.({ isOnline: false }) })
    expect(await screen.findByRole('button', { name: 'AI Receptionist' })).toBeTruthy()
    expect(screen.queryByRole('button', { name: 'AI Receptionist (1)' })).toBeNull()
    // The till hands over only a copy that says when it was fetched (seven days at most).
    loadSaved({ day: null, fetchedAt: Date.parse('2026-11-24T15:00:00Z'), messages: [message] })
    const dialog = await openInbox()
    expect(within(dialog).getByText('Showing saved messages. They may be out of date.')).toBeTruthy()
    expect(within(dialog).getByText('Example Caller')).toBeTruthy()
  })
})

it('ships all receptionist and plural labels in the six till languages', () => {
  const shape = (value: Record<string, unknown>, prefix = ''): string[] => Object.entries(value).flatMap(([key, text]) =>
    typeof text === 'object' && text !== null ? shape(text as Record<string, unknown>, `${prefix}${key}.`) : [`${prefix}${key}`]).sort()
  for (const [locale, title] of [
    [en, 'AI Receptionist'], [el, 'Τηλεφωνητής AI'], [de, 'KI-Telefonassistent'],
    [fr, 'Assistant téléphonique IA'], [itLocale, 'Assistente telefonico IA'], [sq, 'Asistenti telefonik AI'],
  ] as const) {
    expect(shape(locale.aiReceptionist)).toEqual(shape(en.aiReceptionist))
    expect(locale.aiReceptionist.title).toBe(title)
    expect(locale.aiReceptionist.notice_one).toBeTruthy()
    expect(locale.aiReceptionist.notice_other).toContain('{{count}}')
  }
})
