import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

// BOX (BOX by COSMOTE food delivery) has no self-service partner portal: the
// merchant is onboarded by The Small through the web Admin Dashboard, exactly
// like efood. The till therefore never collects BOX credentials -- its card is a
// read-only status view (pending / connected / last error) with a single
// "Open Admin Dashboard" action, and it never opens the credential modal.
//
// The server marks such plugins with `read_only_admin_setup: true`; the page
// honours that flag data-driven and keeps a local id set as the fallback for
// older servers that do not send it yet.

vi.mock('../../hooks/useSupportSession', () => ({
  useSupportSession: () => mocks.support ? { snapshot: { state: 'connected', session_id: 'support' } } : null,
}))

const mocks = vi.hoisted(() => ({
  support: true,
  getSetting: vi.fn((_section: string, key: string) => {
    if (key === 'branch_id') return 'branch-1'
    if (key === 'organization_id') return 'org-1'
    return null
  }),
  openExternalUrl: vi.fn(),
  posApiGet: vi.fn(),
  posApiPost: vi.fn(),
}))

vi.mock('framer-motion', () => ({
  motion: new Proxy(
    {},
    {
      get: (_target, tag: string) =>
        ({ children, ...props }: React.HTMLAttributes<HTMLElement>) => {
          const Component = tag as keyof React.JSX.IntrinsicElements
          return <Component {...props}>{children}</Component>
        },
    },
  ),
}))

vi.mock('react-i18next', () => ({
  useTranslation: () => ({
    t: (_key: string, fallback: string) => fallback,
  }),
}))

vi.mock('../../contexts/theme-context', () => ({
  useTheme: () => ({ resolvedTheme: 'light' }),
}))

vi.mock('../../utils/format', () => ({
  formatTime: (value: string) => value,
}))

vi.mock('../../hooks/useAcquiredModules', () => ({
  MODULE_IDS: {
    DELIVERY: 'delivery',
    ROOMS: 'rooms',
    PRODUCT_CATALOG: 'product_catalog',
    STAFF_SCHEDULE: 'staff_schedule',
  },
  useAcquiredModules: () => ({
    isLoading: false,
    refetch: vi.fn(),
  }),
}))

vi.mock('../../components/ui/pos-glass-components', () => ({
  LiquidGlassModal: ({
    children,
    isOpen,
    title,
  }: {
    children: React.ReactNode
    isOpen: boolean
    title: React.ReactNode
  }) => (isOpen ? <div role="dialog" aria-label={String(title)}>{children}</div> : null),
  POSGlassButton: ({
    children,
    loading: _loading,
    ...props
  }: React.ButtonHTMLAttributes<HTMLButtonElement> & { loading?: boolean }) => (
    <button {...props}>{children}</button>
  ),
  POSGlassInput: ({
    label,
    ...props
  }: React.InputHTMLAttributes<HTMLInputElement> & { label: string }) => (
    <label>
      {label}
      <input {...props} />
    </label>
  ),
}))

vi.mock('../../utils/api-helpers', () => ({
  posApiGet: mocks.posApiGet,
  posApiPost: mocks.posApiPost,
}))

vi.mock('../../utils/external-url', () => ({
  openExternalUrl: mocks.openExternalUrl,
}))

vi.mock('../../hooks/useTerminalSettings', () => ({
  useTerminalSettings: () => ({
    getSetting: mocks.getSetting,
  }),
}))

vi.mock('../../services/offline-page-capabilities', () => ({
  getOfflineActionState: () => ({ disabled: false, message: null }),
}))

vi.mock('../../utils/plugin-icons', () => ({
  getPluginLogo: () => null,
}))

vi.mock('../../components/ui/page-motion', () => ({
  pageMotionContainer: {},
  pageMotionItem: {},
}))

vi.mock('../../../lib', () => ({
  getBridge: () => ({
    ecr: {
      getDevices: vi.fn().mockResolvedValue([]),
      updateDevice: vi.fn(),
      disconnectDevice: vi.fn(),
    },
  }),
}))

vi.mock('../../services/terminal-credentials', () => ({
  getCachedTerminalCredentials: () => ({ organizationId: '', branchId: '', terminalId: '' }),
}))

import IntegrationsPage from '../IntegrationsPage'

type RemoteItem = Record<string, unknown>

const boxItem = (overrides: RemoteItem = {}): RemoteItem => ({
  plugin_id: 'box',
  provider: 'box',
  name: 'BOX',
  category: 'delivery',
  is_purchased: true,
  status: 'pending',
  requires_partner_credentials: false,
  read_only_admin_setup: true,
  last_error: null,
  ...overrides,
})

const ADMIN_BOX_URL =
  'https://admin.example/plugins?plugin=box&branch_id=branch-1&organization_id=org-1'

// The page header repeats "Connected"/"Pending" in its stats tiles, so status
// text is asserted inside the card's info block (the heading's parent).
const cardInfo = (name: string) => {
  const heading = screen.getByRole('heading', { name })
  return within(heading.parentElement as HTMLElement)
}

const expectNoCredentialSurface = () => {
  expect(screen.queryByRole('switch')).not.toBeInTheDocument()
  expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
  expect(screen.queryByLabelText('API Key')).not.toBeInTheDocument()
  expect(screen.queryByLabelText('API Secret')).not.toBeInTheDocument()
  expect(screen.queryByText('Partner credentials required')).not.toBeInTheDocument()
}

describe('BOX card is Admin-Dashboard-managed on the till', () => {
  beforeEach(() => {
    mocks.support = true
    vi.spyOn(document, 'hasFocus').mockReturnValue(true)
    localStorage.clear()
    localStorage.setItem('admin_dashboard_url', 'https://admin.example/')
    mocks.openExternalUrl.mockReset()
    mocks.openExternalUrl.mockResolvedValue(true)
    mocks.posApiPost.mockReset()
    mocks.posApiGet.mockReset()
  })

  // RTL auto-cleanup is off in this vitest setup: unmount explicitly so the
  // previous render's cards never leak into the next assertion.
  afterEach(() => {
    cleanup()
  })

  const serve = (items: RemoteItem[]) => {
    mocks.posApiGet.mockResolvedValue({
      success: true,
      data: { branch_id: 'branch-1', integrations: items },
    })
  }

  it('routes a pending BOX card to the Admin Dashboard and never opens the credential modal', async () => {
    serve([boxItem()])
    render(<IntegrationsPage />)

    await screen.findByText('BOX')
    const card = cardInfo('BOX')
    expect(card.getByText('Pending')).toBeInTheDocument()
    expect(
      card.getByText(
        'Set up in the Admin Dashboard. The connection becomes active with the first order received.',
      ),
    ).toBeInTheDocument()
    expectNoCredentialSurface()

    fireEvent.click(screen.getByRole('button', { name: 'Open Admin Dashboard' }))

    await waitFor(() => {
      expect(mocks.openExternalUrl).toHaveBeenCalledWith(ADMIN_BOX_URL)
    })
    expectNoCredentialSurface()
    expect(mocks.posApiPost).not.toHaveBeenCalled()
  })

  it.each([
    ['Network timeout. efood day-start open is in progress or its outcome is unknown. Automatic retry is disabled; check the shop in efood.',
      'Opening could not be confirmed. Check the shop in efood before trying again.'],
    ['401 Unauthorized', 'The connection could not sign in. Check the account in the dashboard.'],
    ['ECONNRESET', 'The service did not respond. Check your connection and try again.'],
    ['missing setup', 'Setup is incomplete. Finish it in the dashboard.'],
    ['pending approval', 'Activation is pending. Check with the provider.'],
  ])('explains %s and keeps the provider text in support details', async (error, sentence) => {
    serve([boxItem({ status: 'connected', last_error: error })])
    render(<IntegrationsPage />)
    await screen.findByText('BOX')
    const card = cardInfo('BOX')
    expect(card.getByText(sentence)).toBeVisible()
    expect(card.getByText(error).closest('details')).not.toHaveAttribute('open')
  })

  it('shows connected state plus the server-reported last error read-only', async () => {
    serve([boxItem({ status: 'connected', last_error: 'Webhook signature mismatch' })])
    render(<IntegrationsPage />)

    await screen.findByText('BOX')
    const card = cardInfo('BOX')
    expect(card.getByText('Connected')).toBeInTheDocument()
    expect(card.getByText('The webhook signature did not match. Check the signing key in the dashboard.')).toBeVisible()
    const details = card.getByText('Webhook signature mismatch').closest('details')!
    expect(details).not.toHaveAttribute('open')
    fireEvent.click(card.getByText('Support details'))
    expect(details).toHaveAttribute('open')
    expectNoCredentialSurface()
    expect(screen.getByRole('button', { name: 'Open Admin Dashboard' })).toBeInTheDocument()
  })

  it('still treats BOX as admin-managed when an older server omits read_only_admin_setup', async () => {
    // Stale catalog metadata may even claim partner credentials: the admin
    // affordance must win over the amber lock.
    serve([
      boxItem({
        read_only_admin_setup: undefined,
        requires_partner_credentials: true,
        status: 'inactive',
      }),
    ])
    render(<IntegrationsPage />)

    await screen.findByText('BOX')
    expectNoCredentialSurface()
    fireEvent.click(screen.getByRole('button', { name: 'Open Admin Dashboard' }))
    await waitFor(() => {
      expect(mocks.openExternalUrl).toHaveBeenCalledWith(ADMIN_BOX_URL)
    })
  })

  it('honours read_only_admin_setup from the server for any plugin (data-driven, not id-listed)', async () => {
    // bolt_food is not in the local fallback set (wolt joined it with #210), so
    // only the server flag can make this card admin-managed.
    serve([
      {
        plugin_id: 'bolt_food',
        provider: 'bolt_food',
        name: 'Bolt Food',
        category: 'delivery',
        is_purchased: true,
        status: 'connected',
        read_only_admin_setup: true,
      },
    ])
    render(<IntegrationsPage />)

    await screen.findByText('Bolt Food')
    expect(screen.queryByRole('switch')).not.toBeInTheDocument()
    fireEvent.click(screen.getByRole('button', { name: 'Open Admin Dashboard' }))
    await waitFor(() => {
      expect(mocks.openExternalUrl).toHaveBeenCalledWith(
        'https://admin.example/plugins?plugin=bolt_food&branch_id=branch-1&organization_id=org-1',
      )
    })
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument()
  })

  it('keeps the credential toggle for a plugin the server does not mark admin-managed', async () => {
    serve([
      {
        plugin_id: 'acme_crm',
        provider: 'acme_crm',
        name: 'ACME CRM',
        category: 'other',
        is_purchased: true,
        status: 'inactive',
        read_only_admin_setup: false,
      },
    ])
    render(<IntegrationsPage />)

    await screen.findByText('ACME CRM')
    expect(screen.getByRole('switch')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Open Admin Dashboard' })).not.toBeInTheDocument()
  })

  it.each(['glovo', 'google_analytics'])('keeps %s admin-managed when an older server sends a false setup flag', async pluginId => {
    serve([{ plugin_id: pluginId, provider: pluginId, name: pluginId, is_purchased: true,
      status: 'inactive', read_only_admin_setup: false }])
    render(<IntegrationsPage />)
    await screen.findByRole('heading', { name: pluginId })
    expectNoCredentialSurface()
    expect(screen.getByRole('button', { name: 'Open Admin Dashboard' })).toBeInTheDocument()
  })

  it('manual refresh updates direct enable state and the separate legacy reporting flag together', async () => {
    let enabled = true
    mocks.posApiGet.mockImplementation(async (path: string) => path === '/pos/integrations'
      ? { success: true, data: { branch_id: 'branch-1', integrations: [
        { plugin_id: 'fiscalization_gr', provider: 'fiscalization_gr', name: 'AADE Direct', is_purchased: true, is_enabled: enabled, status: 'connected', read_only_admin_setup: true,
          settings: { environment: enabled ? 'test' : 'production' }, environment: 'production' },
        { plugin_id: 'mydata', provider: 'mydata', name: 'MyData', is_purchased: true, status: 'connected' },
      ] } }
      : { success: true, data: { config: { mode: 'provider', status: 'connected' }, provider_status: { is_enabled: enabled } } })
    render(<IntegrationsPage />)
    await screen.findByText('AADE Direct')
    expect(cardInfo('AADE Direct').getByText('Connected')).toBeInTheDocument()
    expect(cardInfo('AADE Direct').getByText('Environment: Test')).toBeInTheDocument()
    expect(cardInfo('AADE Direct').queryByText(/Receipts are sent/)).not.toBeInTheDocument()
    expect(screen.getByText('Receipts are sent to the tax office (AADE) automatically.')).toBeInTheDocument()
    enabled = false
    fireEvent.click(screen.getByRole('button', { name: 'Refresh' }))
    await waitFor(() => expect(cardInfo('AADE Direct').getByText('Not Connected')).toBeInTheDocument())
    expect(cardInfo('AADE Direct').getByText('Environment: Live')).toBeInTheDocument()
    expect(screen.queryByText('Receipts are sent to the tax office (AADE) automatically.')).not.toBeInTheDocument()
    expect(mocks.posApiGet.mock.calls.filter(([path]) => path === '/pos/mydata/config')).toHaveLength(2)
  })
})
