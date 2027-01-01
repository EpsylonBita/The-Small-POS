import { beforeEach, describe, expect, it, vi } from 'vitest'

const mocks = vi.hoisted(() => ({ invoke: vi.fn() }))

vi.mock('@tauri-apps/api/core', () => ({ invoke: mocks.invoke }))

import { TauriBridge } from '../ipc-adapter'

const sessionId = '11111111-1111-4111-8111-111111111111'
const customerId = '22222222-2222-4222-8222-222222222222'
const repairId = '33333333-3333-4333-8333-333333333333'
const messageId = '44444444-4444-4444-8444-444444444444'

describe('Customer Messaging native IPC transport', () => {
  beforeEach(() => {
    mocks.invoke.mockReset()
    mocks.invoke.mockResolvedValue({})
  })

  it('carries the exact minimal send payload and stable operation key', async () => {
    const bridge = new TauriBridge()
    await bridge.customerMessaging.send({
      staffSessionId: sessionId,
      customerId,
      repairId,
      repairVersion: 7,
      idempotencyKey: `repair-ready:${repairId}:v7`,
    })
    expect(mocks.invoke).toHaveBeenCalledWith('customer_messaging_request', { input: {
      staffSessionId: sessionId,
      path: '/api/pos/customer-messaging/messages/send',
      method: 'POST',
      body: {
        customer_id: customerId,
        repair_id: repairId,
        repair_version: 7,
        idempotency_key: `repair-ready:${repairId}:v7`,
      },
    } })
  })

  it('does not drop retry operation idempotency at the native boundary', async () => {
    const bridge = new TauriBridge()
    await bridge.customerMessaging.retry({
      staffSessionId: sessionId,
      messageId,
      idempotencyKey: 'retry-stable-operation',
    })
    expect(mocks.invoke).toHaveBeenCalledWith('customer_messaging_request', { input: expect.objectContaining({
      body: { idempotency_key: 'retry-stable-operation' },
    }) })
  })

  it('keeps shift identity out of request bodies and encodes availability lookups', async () => {
    const bridge = new TauriBridge()
    const actor = { staffSessionId: sessionId, shiftStaffId: repairId }
    const request = { customerId, eventType: 'product.available', sourceEntityId: repairId, explicitRequest: true } as const
    await bridge.customerMessaging.interests({ ...actor, customerId })
    await bridge.customerMessaging.catalog({ ...actor, eventType: 'product.available', query: 'A+B & 10%', page: 2 })
    await bridge.customerMessaging.registerInterest({ ...actor, ...request })
    await bridge.customerMessaging.revokeInterest({ ...actor, customerId, interestId: messageId })
    const path = '/api/pos/customer-messaging/interests'
    const calls = [
      { method: 'GET', path: `${path}?customer_id=${customerId}&limit=100` },
      { method: 'GET', path: `${path}/catalog?event_type=product.available&q=A%2BB%20%26%2010%25&page=2` },
      { method: 'POST', path, body: request },
      { method: 'DELETE', path: `${path}?customer_id=${customerId}&interest_id=${messageId}` },
    ]
    expect(mocks.invoke.mock.calls).toEqual(calls.map(call => ['customer_messaging_request', { input: { ...actor, ...call } }]))
  })

  it('posts the exact transactional preference contract to the fixed POS route', async () => {
    const bridge = new TauriBridge()
    await bridge.customerMessaging.preference({
      staffSessionId: sessionId,
      customerId,
      decision: 'allow',
      channel: 'whatsapp',
      connectionId: sessionId,
    })
    expect(mocks.invoke).toHaveBeenCalledWith('customer_messaging_request', { input: {
      staffSessionId: sessionId,
      path: '/api/pos/customer-messaging',
      method: 'POST',
      body: {
        customer_id: customerId,
        decision: 'allow',
        channel: 'whatsapp',
        connection_id: sessionId,
        purpose: 'transactional',
      },
    } })
  })
})
