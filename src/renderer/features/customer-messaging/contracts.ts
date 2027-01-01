import type {
  CustomerMessagingInterestEventType,
  CustomerMessagingInterestListResponse,
  CustomerMessagingInterestRegisterRequest,
  CustomerMessagingInterestRegisterResponse,
  CustomerMessagingInterestRevokeRequest,
  CustomerMessagingInterestRevokeResponse,
  CustomerMessagingInterestCatalogResponse,
  CustomerMessagingManualSendResponse,
  CustomerMessagingPosWorkspace,
  CustomerMessagingRetryResponse,
} from '../../../shared/types/customer-messaging'

export type StaffRequest = { staffSessionId: string; shiftStaffId?: string }

export function messagingRefusalText(error: unknown) {
  const code = error instanceof Error ? error.message : error
  if (code === 'CUSTOMER_MESSAGING_STAFF_SESSION_REQUIRED') return 'customerMessaging.sessionRequired'
  if (code === 'CUSTOMER_MESSAGING_ACCESS_DENIED') return 'customerMessaging.unavailable'
  return null
}

export interface CustomerMessagingHistoryInput extends StaffRequest {
  customerId: string
  before?: string
  limit: number
}

export interface CustomerMessagingSendInput extends StaffRequest {
  customerId: string
  repairId: string
  repairVersion: number
  idempotencyKey: string
}

export interface CustomerMessagingRetryInput extends StaffRequest {
  messageId: string
  idempotencyKey: string
}

export interface CustomerMessagingLinkInput extends StaffRequest {
  customerId: string
  connectionId: string
  expiresInSeconds?: number
}

export interface CustomerMessagingLinkResponse {
  sessionId: string
  deepLink: string
  expiresAt: string
}

export interface CustomerMessagingPreferenceInput extends StaffRequest {
  customerId: string
  decision: 'allow' | 'deny' | 'no_preference'
  channel: 'sms' | 'whatsapp' | null
  connectionId: string | null
}

export interface CustomerMessagingPreferenceResponse {
  preference: {
    id: string
    decision: 'allow' | 'deny' | 'no_preference'
    channel: 'sms' | 'whatsapp' | 'telegram' | 'viber' | null
    version: number
    effectiveAt: string
  }
  identity: {
    action: 'provisioned' | 'revoked' | 'unchanged' | 'not_applicable'
    channel: 'sms' | 'whatsapp' | 'telegram' | 'viber' | null
  }
}

export interface CustomerMessagingBridge {
  interests(input: StaffRequest & { customerId: string }): Promise<CustomerMessagingInterestListResponse>
  catalog(input: StaffRequest & { eventType: CustomerMessagingInterestEventType; query: string; page: number }): Promise<CustomerMessagingInterestCatalogResponse>
  registerInterest(input: StaffRequest & CustomerMessagingInterestRegisterRequest): Promise<CustomerMessagingInterestRegisterResponse>
  revokeInterest(input: StaffRequest & CustomerMessagingInterestRevokeRequest): Promise<CustomerMessagingInterestRevokeResponse>
  history(input: CustomerMessagingHistoryInput): Promise<CustomerMessagingPosWorkspace>
  preference(input: CustomerMessagingPreferenceInput): Promise<CustomerMessagingPreferenceResponse>
  send(input: CustomerMessagingSendInput): Promise<CustomerMessagingManualSendResponse>
  retry(input: CustomerMessagingRetryInput): Promise<CustomerMessagingRetryResponse>
  link(input: CustomerMessagingLinkInput): Promise<CustomerMessagingLinkResponse>
}
