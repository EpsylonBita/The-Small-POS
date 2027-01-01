import { z } from 'zod'

import { getBridge } from '../../../lib/ipc-adapter'
import { currentCustomerMessagingAssignment, storeLacksModule } from '../../services/store-acquisitions'
import type {
  CustomerMessagingBridge,
  StaffRequest,
  CustomerMessagingHistoryInput,
  CustomerMessagingLinkInput,
  CustomerMessagingPreferenceInput,
  CustomerMessagingRetryInput,
  CustomerMessagingSendInput,
} from './contracts'
import {
  type CustomerMessagingInterestEventType,
  type CustomerMessagingInterestRegisterRequest,
  customerMessagingInterestCatalogResponseSchema,
  customerMessagingInterestListResponseSchema,
  customerMessagingInterestRegisterRequestSchema,
  customerMessagingInterestRegisterResponseSchema,
  customerMessagingInterestRevokeResponseSchema,
  customerMessagingManualSendResponseSchema,
  customerMessagingPosWorkspaceSchema,
  customerMessagingRetryResponseSchema,
} from '../../../shared/types/customer-messaging'

const CANONICAL_UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i
const customerMessagingPreferenceResponseSchema = z.object({
  preference: z.object({
    id: z.string().guid(),
    decision: z.enum(['allow', 'deny', 'no_preference']),
    channel: z.enum(['sms', 'whatsapp', 'telegram', 'viber']).nullable(),
    version: z.number().int().positive(),
    effectiveAt: z.string().datetime({ offset: true }),
  }).strict(),
  identity: z.object({
    action: z.enum(['provisioned', 'revoked', 'unchanged', 'not_applicable']),
    channel: z.enum(['sms', 'whatsapp', 'telegram', 'viber']).nullable(),
  }).strict(),
}).strict()

export interface CustomerMessagingServiceBridge {
  staffAuth: { getSession(): Promise<unknown> }
  customerMessaging: CustomerMessagingBridge
}

function sessionIdFrom(value: unknown): string {
  const sessionId = value && typeof value === 'object'
    ? (value as { sessionId?: unknown }).sessionId
    : null
  if (typeof sessionId !== 'string' || !CANONICAL_UUID.test(sessionId)) {
    throw new Error('CUSTOMER_MESSAGING_STAFF_SESSION_REQUIRED')
  }
  return sessionId
}

function assertCatalog(eventType: CustomerMessagingInterestEventType) {
  if (storeLacksModule(eventType === 'product.available' ? 'product_catalog' : 'service_catalog')) {
    throw new Error('CUSTOMER_MESSAGING_CATALOG_UNAVAILABLE')
  }
}

export class CustomerMessagingService {
  constructor(private readonly bridge: CustomerMessagingServiceBridge = getBridge(), private readonly shiftStaffId?: string) {}

  // Never consult the server for a grant here. A revoke or Sync Now during
  // either await invalidates this operation, even on the same terminal.
  private async withSession<T>(request: (staff: StaffRequest) => Promise<T>): Promise<T> {
    const assignment = currentCustomerMessagingAssignment()
    const assertCurrent = () => {
      if (assignment === null || assignment !== currentCustomerMessagingAssignment()) {
        throw new Error('CUSTOMER_MESSAGING_NOT_ASSIGNED')
      }
    }
    assertCurrent()
    const sessionId = sessionIdFrom(await this.bridge.staffAuth.getSession())
    assertCurrent()
    const result = await request({ staffSessionId: sessionId, shiftStaffId: this.shiftStaffId })
    assertCurrent()
    return result
  }

  async history(customerId: string, before?: string) {
    const result = await this.withSession(staff => this.bridge.customerMessaging.history({
      ...staff, customerId, before, limit: 25,
    } satisfies CustomerMessagingHistoryInput))
    const workspace = customerMessagingPosWorkspaceSchema.parse(result)
    if (workspace.customerId !== customerId) throw new Error('CUSTOMER_MESSAGING_RESPONSE_INVALID')
    return workspace
  }

  async interests(customerId: string) {
    const result = await this.withSession(staff =>
      this.bridge.customerMessaging.interests({ ...staff, customerId }))
    return customerMessagingInterestListResponseSchema.parse(result).interests
  }

  async catalog(eventType: CustomerMessagingInterestEventType, query: string, page: number) {
    const result = await this.withSession(staff => {
      assertCatalog(eventType)
      return this.bridge.customerMessaging.catalog({ ...staff, eventType, query, page })
    })
    return customerMessagingInterestCatalogResponseSchema.parse(result)
  }

  async registerInterest(input: CustomerMessagingInterestRegisterRequest) {
    const request = customerMessagingInterestRegisterRequestSchema.parse(input)
    const result = await this.withSession(staff => {
      assertCatalog(request.eventType)
      return this.bridge.customerMessaging.registerInterest({ ...request, ...staff })
    })
    return customerMessagingInterestRegisterResponseSchema.parse(result)
  }

  async revokeInterest(customerId: string, interestId: string) {
    const result = await this.withSession(staff =>
      this.bridge.customerMessaging.revokeInterest({ ...staff, customerId, interestId }))
    const response = customerMessagingInterestRevokeResponseSchema.parse(result)
    if (response.interestId !== interestId) throw new Error('CUSTOMER_MESSAGING_RESPONSE_INVALID')
    return response
  }

  async send(input: Omit<CustomerMessagingSendInput, keyof StaffRequest>) {
    return customerMessagingManualSendResponseSchema.parse(
      await this.withSession(staff => this.bridge.customerMessaging.send({ ...input, ...staff })),
    )
  }

  async preference(input: Omit<CustomerMessagingPreferenceInput, keyof StaffRequest>) {
    return customerMessagingPreferenceResponseSchema.parse(
      await this.withSession(staff => this.bridge.customerMessaging.preference({ ...input, ...staff })),
    )
  }

  async retry(input: Omit<CustomerMessagingRetryInput, keyof StaffRequest>) {
    return customerMessagingRetryResponseSchema.parse(
      await this.withSession(staff => this.bridge.customerMessaging.retry({ ...input, ...staff })),
    )
  }

  async link(input: Omit<CustomerMessagingLinkInput, keyof StaffRequest>) {
    const result = await this.withSession(staff => this.bridge.customerMessaging.link({ ...input, ...staff }))
    if (
      !CANONICAL_UUID.test(result.sessionId) ||
      !/^https:\/\/t\.me\/[^\s]{1,1000}$/.test(result.deepLink) ||
      !Number.isFinite(Date.parse(result.expiresAt))
    ) throw new Error('CUSTOMER_MESSAGING_RESPONSE_INVALID')
    return result
  }
}

export const customerMessagingService = new CustomerMessagingService()
