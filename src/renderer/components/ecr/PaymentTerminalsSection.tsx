/**
 * PaymentTerminalsSection - ECR Device Management for Settings Modal
 *
 * A redesigned payment terminals interface that matches the liquid glass
 * design language of the settings modal. Replaces the embedded page approach.
 */

import React, { useState, useEffect, useCallback, useMemo, useRef } from 'react'
import { solidButton, StatusLine } from '../settings/SettingsKit'
import { useTranslation } from 'react-i18next'
import { toast } from 'react-hot-toast'
import { getBridge, offEvent, onEvent } from '../../../lib'
import {
  ArrowLeft,
  CreditCard,
  Plus,
  RefreshCw,
  Search,
  Loader2,
  AlertCircle,
  CheckCircle,
  XCircle,
  ChevronDown,
} from 'lucide-react'
import { liquidGlassModalButton } from '../../styles/designSystem'
import { TerminalCardCompact } from './TerminalCardCompact'
import { TerminalDiscoveryModal } from './TerminalDiscoveryModal'
import { TerminalConfigModal } from './TerminalConfigModal'
import {
  type EcrDeviceAdmission,
  type EcrDeviceType,
  ecrAdmissionErrorMessage,
  ecrDeviceSettingsSection,
  ecrDeviceUpdatePatch,
  ecrNeedsPluginMessage,
  ecrNotAdmittedMessage,
  ecrSaveNeedsAdmission,
  ecrTypeRequiredMessage,
  isEcrDeviceAdmitted,
  isEcrTypeAdmitted,
  loadEcrDeviceAdmission,
  resolveEcrDeviceType,
  storedEcrDeviceType,
} from '../../utils/ecr-device-type'

// ============================================================
// TYPES
// ============================================================

type ConnectionType = 'bluetooth' | 'serial_usb' | 'network'
type Protocol = 'generic' | 'zvt' | 'pax'
type DeviceState = 'disconnected' | 'connecting' | 'connected' | 'busy' | 'error'

interface ECRDevice {
  id: string
  name: string
  /** The stored type ('' when native has none); native admits and uses the device by it. */
  deviceType: string
  /** The util's resolution (RBS / ELIO identity wins); null = only the user can tell. */
  resolvedType?: EcrDeviceType | null
  /** Native's own `admitted` flag from ecr_get_devices. */
  nativeAdmitted?: boolean
  brand?: string
  connectionType: ConnectionType
  connectionDetails: Record<string, unknown>
  protocol: Protocol
  terminalId?: string
  merchantId?: string
  isDefault: boolean
  enabled: boolean
  settings: Record<string, unknown>
  createdAt?: string
  updatedAt?: string
}

interface ECRDeviceStatus {
  deviceId: string
  state: DeviceState
  isOnline: boolean
  lastSeen?: Date
  errorMessage?: string
}

interface DiscoveredDevice {
  name: string
  deviceType: string
  connectionType: ConnectionType
  connectionDetails: Record<string, unknown>
  manufacturer?: string
  model?: string
  isConfigured: boolean
  isSupported: boolean
  unsupportedReason?: string
  discoverySource?: string
}

interface DiscoveryResponse {
  devices: DiscoveredDevice[]
  warnings?: string[]
}

interface TerminalStats {
  total: number
  connected: number
  disconnected: number
  error: number
}

const asDeviceState = (value: unknown): DeviceState => {
  const normalized = String(value || '').toLowerCase()
  if (
    normalized === 'disconnected' ||
    normalized === 'connecting' ||
    normalized === 'connected' ||
    normalized === 'busy' ||
    normalized === 'error'
  ) {
    return normalized
  }
  return 'disconnected'
}

const asConnectionType = (value: unknown): ConnectionType => {
  const normalized = String(value || '').toLowerCase()
  if (normalized === 'bluetooth' || normalized === 'network' || normalized === 'serial_usb') {
    return normalized
  }
  return 'serial_usb'
}

const asProtocol = (value: unknown): Protocol => {
  const normalized = String(value || '').toLowerCase()
  if (normalized === 'generic' || normalized === 'zvt' || normalized === 'pax') {
    return normalized
  }
  return 'zvt'
}

const buildConnectionDetails = (
  payload: any,
  connectionType: ConnectionType
): Record<string, unknown> => {
  if (payload?.connectionDetails && typeof payload.connectionDetails === 'object') {
    return payload.connectionDetails
  }

  if (connectionType === 'network') {
    return {
      type: 'network',
      ip: payload?.ip_address ?? payload?.ipAddress ?? '',
      port: payload?.tcp_port ?? payload?.tcpPort ?? 20007,
    }
  }

  if (connectionType === 'bluetooth') {
    return {
      type: 'bluetooth',
      address: payload?.mac_address ?? payload?.macAddress ?? '',
      channel: payload?.bt_channel ?? payload?.btChannel ?? 1,
    }
  }

  return {
    type: 'serial_usb',
    port: payload?.com_port ?? payload?.comPort ?? '',
    baudRate: payload?.baud_rate ?? payload?.baudRate ?? 9600,
  }
}

const extractDeviceId = (payload: any): string | null => {
  if (typeof payload === 'string' && payload.trim()) return payload.trim()
  const candidate = payload?.deviceId ?? payload?.device_id ?? payload?.id
  return typeof candidate === 'string' && candidate.trim() ? candidate.trim() : null
}

const normalizeTerminalDevice = (payload: any): ECRDevice => {
  const connectionType = asConnectionType(payload?.connectionType ?? payload?.connection_type)

  return {
    id: typeof payload?.id === 'string' ? payload.id : '',
    name: typeof payload?.name === 'string' ? payload.name : '',
    deviceType: storedEcrDeviceType(payload) ?? '',
    resolvedType: resolveEcrDeviceType(payload),
    nativeAdmitted: payload?.admitted === true,
    brand: typeof payload?.brand === 'string' ? payload.brand : undefined,
    connectionType,
    connectionDetails: buildConnectionDetails(payload, connectionType),
    protocol: asProtocol(payload?.protocol),
    terminalId:
      typeof payload?.terminalId === 'string'
        ? payload.terminalId
        : typeof payload?.terminal_id === 'string'
          ? payload.terminal_id
          : undefined,
    merchantId:
      typeof payload?.merchantId === 'string'
        ? payload.merchantId
        : typeof payload?.merchant_id === 'string'
          ? payload.merchant_id
          : undefined,
    isDefault: payload?.isDefault === true || payload?.is_default === true,
    enabled: payload?.enabled !== false,
    settings: payload?.settings && typeof payload.settings === 'object' ? payload.settings : {},
    createdAt:
      typeof payload?.createdAt === 'string'
        ? payload.createdAt
        : typeof payload?.created_at === 'string'
          ? payload.created_at
          : undefined,
    updatedAt:
      typeof payload?.updatedAt === 'string'
        ? payload.updatedAt
        : typeof payload?.updated_at === 'string'
          ? payload.updated_at
          : undefined,
  }
}

const toDeviceList = (payload: any): ECRDevice[] => {
  const rawDevices = Array.isArray(payload)
    ? payload
    : Array.isArray(payload?.devices)
      ? payload.devices
      : Array.isArray(payload?.data?.devices)
        ? payload.data.devices
        : []

  // Listed by stored type (what native uses), so a fiscal register saved as a
  // card terminal stays visible here with its state and can be disabled/removed.
  return rawDevices
    .filter((device: any) => ecrDeviceSettingsSection(device) === 'payment_terminal')
    .map((device: any) => normalizeTerminalDevice(device))
}

const normalizeDiscoveredDevice = (payload: any): DiscoveredDevice => ({
  name: typeof payload?.name === 'string' ? payload.name : '',
  // '' = unknown: the config form then requires an explicit type choice.
  deviceType: resolveEcrDeviceType(payload) ?? '',
  connectionType: asConnectionType(payload?.connectionType ?? payload?.connection_type),
  connectionDetails:
    payload?.connectionDetails && typeof payload.connectionDetails === 'object'
      ? payload.connectionDetails
      : {},
  manufacturer:
    typeof payload?.manufacturer === 'string' && payload.manufacturer.trim()
      ? payload.manufacturer
      : undefined,
  model: typeof payload?.model === 'string' && payload.model.trim() ? payload.model : undefined,
  isConfigured: payload?.isConfigured === true,
  isSupported: payload?.isSupported !== false,
  unsupportedReason:
    typeof payload?.unsupportedReason === 'string' && payload.unsupportedReason.trim()
      ? payload.unsupportedReason
      : undefined,
  discoverySource:
    typeof payload?.discoverySource === 'string' && payload.discoverySource.trim()
      ? payload.discoverySource
      : undefined,
})

const toDiscoveryResponse = (payload: any): DiscoveryResponse => {
  const rawDevices = Array.isArray(payload)
    ? payload
    : Array.isArray(payload?.devices)
      ? payload.devices
      : Array.isArray(payload?.data?.devices)
        ? payload.data.devices
        : []
  const rawWarnings = Array.isArray(payload?.warnings)
    ? payload.warnings
    : Array.isArray(payload?.data?.warnings)
      ? payload.data.warnings
      : []

  // Fiscal registers stay listed; the discovery modal points them to Cash Register setup.
  return {
    devices: rawDevices.map((device: any) => normalizeDiscoveredDevice(device)),
    warnings: rawWarnings.filter(
      (warning: unknown): warning is string => typeof warning === 'string' && warning.trim().length > 0
    ),
  }
}

const toStatusMap = (payload: any): Record<string, ECRDeviceStatus> => {
  const map: Record<string, ECRDeviceStatus> = {}
  const statusItems = Array.isArray(payload?.statuses)
    ? payload.statuses
    : Array.isArray(payload)
      ? payload
      : []

  for (const item of statusItems) {
    const deviceId = extractDeviceId(item)
    if (!deviceId) continue
    const state = asDeviceState(item?.state ?? item?.status)
    map[deviceId] = {
      deviceId,
      state,
      isOnline: item?.isOnline ?? item?.connected ?? state === 'connected',
      lastSeen: item?.lastSeen ? new Date(item.lastSeen) : undefined,
      errorMessage: item?.errorMessage ?? item?.error,
    }
  }

  if (Object.keys(map).length === 0 && payload && typeof payload === 'object') {
    for (const [key, value] of Object.entries(payload)) {
      if (!value || typeof value !== 'object') continue
      const state = asDeviceState((value as any).state ?? (value as any).status)
      map[key] = {
        deviceId: key,
        state,
        isOnline: (value as any).isOnline ?? (value as any).connected ?? state === 'connected',
        lastSeen: (value as any).lastSeen ? new Date((value as any).lastSeen) : undefined,
        errorMessage: (value as any).errorMessage ?? (value as any).error,
      }
    }
  }

  return map
}

// ============================================================
// IPC API
// ============================================================

const ecrAPI = {
  discoverDevices: async (types?: ConnectionType[]): Promise<DiscoveryResponse> => {
    const result = await getBridge().ecr.discoverDevices(types)
    return toDiscoveryResponse(result)
  },
  getDevices: async (): Promise<ECRDevice[]> => {
    const result = await getBridge().ecr.getDevices()
    return toDeviceList(result)
  },
  addDevice: async (
    config: Omit<ECRDevice, 'id' | 'createdAt' | 'updatedAt'>
  ): Promise<ECRDevice> => {
    const result: any = await getBridge().ecr.addDevice(config)
    if (result?.success === false) {
      throw Object.assign(new Error(result?.error || 'Failed to add device'), { result })
    }
    return (result?.device ?? result) as ECRDevice
  },
  updateDevice: async (
    deviceId: string,
    updates: Partial<ECRDevice>
  ): Promise<ECRDevice> => {
    const result: any = await getBridge().ecr.updateDevice(deviceId, updates)
    if (!result || result.success === false) {
      throw Object.assign(new Error(result?.error || 'Failed to update device'), { result })
    }
    return (result.device ?? result) as ECRDevice
  },
  removeDevice: async (deviceId: string): Promise<boolean> => {
    const result: any = await getBridge().ecr.removeDevice(deviceId)
    if (typeof result === 'boolean') return result
    return result?.success === true || result?.removed > 0
  },
  connectDevice: async (deviceId: string): Promise<void> => {
    const result: any = await getBridge().ecr.connectDevice(deviceId)
    if (result?.success === false) {
      throw new Error(result?.error || 'Failed to connect device')
    }
  },
  disconnectDevice: async (deviceId: string): Promise<void> => {
    const result: any = await getBridge().ecr.disconnectDevice(deviceId)
    if (result?.success === false) {
      throw new Error(result?.error || 'Failed to disconnect device')
    }
  },
  getDeviceStatus: async (deviceId: string): Promise<ECRDeviceStatus | null> => {
    const result: any = await getBridge().ecr.getDeviceStatus(deviceId)
    const normalized = toStatusMap([result])[deviceId]
    return normalized || null
  },
  getAllStatuses: async (): Promise<Record<string, ECRDeviceStatus>> => {
    const result = await getBridge().ecr.getAllStatuses()
    return toStatusMap(result)
  },
}

// ============================================================
// MINI STAT CARD COMPONENT
// ============================================================

interface MiniStatCardProps {
  label: string
  value: number
  icon: typeof CreditCard
  color: 'yellow' | 'green' | 'gray' | 'red'
}

const colorMap = {
  yellow: {
    text: 'text-yellow-600 dark:text-yellow-300',
    shadow: '',
  },
  green: {
    text: 'text-green-600 dark:text-green-300',
    shadow: '',
  },
  gray: {
    text: 'text-slate-500 dark:text-slate-400',
    shadow: '',
  },
  red: {
    text: 'text-red-600 dark:text-red-300',
    shadow: '',
  },
}

const MiniStatCard: React.FC<MiniStatCardProps> = ({ label, value, icon: Icon, color }) => {
  const colors = colorMap[color]
  return (
    <div className="rounded-2xl p-2 border liquid-glass-modal-border">
      <div className="flex items-center gap-2">
        <Icon size={18} className={`shrink-0 ${colors.text} ${colors.shadow}`} />
        <div>
          <p className="text-lg font-bold liquid-glass-modal-text">{value}</p>
          <p className="text-[10px] liquid-glass-modal-text-muted">{label}</p>
        </div>
      </div>
    </div>
  )
}

// ============================================================
// MAIN SECTION COMPONENT
// ============================================================

interface Props {
  /** Leaves the full-page view; not used when embedded in Settings. */
  onBack?: () => void
  onOpenCashRegisterSetup?: () => void
  /** UI audit wave 7Δ: rendered inside Settings → Cards & cash register (no Back, no page title). */
  embedded?: boolean
}

export const PaymentTerminalsSection: React.FC<Props> = ({
  onBack,
  onOpenCashRegisterSetup,
  embedded = false,
}) => {
  const { t } = useTranslation()

  // State
  const [devices, setDevices] = useState<ECRDevice[]>([])
  const [statuses, setStatuses] = useState<Record<string, ECRDeviceStatus>>({})
  const [loading, setLoading] = useState(true)
  const [isRefreshing, setIsRefreshing] = useState(false)
  const [isOnline, setIsOnline] = useState(navigator.onLine)
  const [showTerminalsList, setShowTerminalsList] = useState(true)

  // Modals
  const [showDiscoveryModal, setShowDiscoveryModal] = useState(false)
  const [showConfigModal, setShowConfigModal] = useState(false)
  const [editingDevice, setEditingDevice] = useState<ECRDevice | undefined>()
  const [selectedDiscoveredDevice, setSelectedDiscoveredDevice] = useState<
    DiscoveredDevice | undefined
  >()

  // Founder rule 08/10/2026: plugin admission of card terminals (undefined = loading,
  // null = unreadable, which admits nothing). Refreshed whenever the section loads.
  const [admission, setAdmission] = useState<EcrDeviceAdmission | null | undefined>(undefined)
  const admissionRequest = useRef<Promise<EcrDeviceAdmission | null> | null>(null)
  const refreshAdmission = useCallback(() => {
    const request: Promise<EcrDeviceAdmission | null> = loadEcrDeviceAdmission(getBridge().ecr).then(
      (result) => {
        if (admissionRequest.current === request) setAdmission(result)
        return result
      }
    )
    admissionRequest.current = request
    return request
  }, [])
  const currentAdmission = useCallback(
    () => admissionRequest.current ?? refreshAdmission(),
    [refreshAdmission]
  )

  // Monitor online status
  useEffect(() => {
    const handleOnline = () => setIsOnline(true)
    const handleOffline = () => setIsOnline(false)

    window.addEventListener('online', handleOnline)
    window.addEventListener('offline', handleOffline)

    return () => {
      window.removeEventListener('online', handleOnline)
      window.removeEventListener('offline', handleOffline)
    }
  }, [])

  // Fetch devices and statuses
  const fetchData = useCallback(async () => {
    try {
      setLoading(true)
      void refreshAdmission()
      const [deviceList, deviceStatuses] = await Promise.all([
        ecrAPI.getDevices(),
        ecrAPI.getAllStatuses(),
      ])
      setDevices(deviceList)
      setStatuses(deviceStatuses)
      return true
    } catch (err) {
      console.error('Failed to fetch ECR devices:', err)
      toast.error(t('ecr.errors.fetchFailed', 'Failed to load payment terminals'))
      return false
    } finally {
      setLoading(false)
    }
  }, [refreshAdmission, t])

  // Initial fetch
  useEffect(() => {
    fetchData()
  }, [fetchData])

  // Set up event listeners for status updates
  useEffect(() => {
    const handleDeviceConnected = (payload: any) => {
      const deviceId = extractDeviceId(payload)
      if (!deviceId) return
      setStatuses((prev) => ({
        ...prev,
        [deviceId]: {
          ...prev[deviceId],
          deviceId,
          state: 'connected',
          isOnline: true,
          lastSeen: new Date(),
        },
      }))
      toast.success(t('ecr.status.connected', 'Terminal connected'))
    }

    const handleDeviceDisconnected = (payload: any) => {
      const deviceId = extractDeviceId(payload)
      if (!deviceId) return
      setStatuses((prev) => ({
        ...prev,
        [deviceId]: {
          ...prev[deviceId],
          deviceId,
          state: 'disconnected',
          isOnline: false,
        },
      }))
    }

    const handleStatusChanged = (payload: any) => {
      const deviceId = extractDeviceId(payload)
      if (!deviceId) return
      const state = asDeviceState(payload?.state ?? payload?.status)
      setStatuses((prev) => ({
        ...prev,
        [deviceId]: {
          ...prev[deviceId],
          deviceId,
          state,
          isOnline: payload?.isOnline ?? payload?.connected ?? state === 'connected',
          lastSeen: payload?.lastSeen ? new Date(payload.lastSeen) : prev[deviceId]?.lastSeen,
          errorMessage: payload?.errorMessage ?? payload?.error,
        },
      }))
    }

    onEvent('ecr:event:device-connected', handleDeviceConnected)
    onEvent('ecr:event:device-disconnected', handleDeviceDisconnected)
    onEvent('ecr:event:device-status-changed', handleStatusChanged)

    return () => {
      offEvent('ecr:event:device-connected', handleDeviceConnected)
      offEvent('ecr:event:device-disconnected', handleDeviceDisconnected)
      offEvent('ecr:event:device-status-changed', handleStatusChanged)
    }
  }, [t])

  // Handlers
  const deviceNotices = useCallback(
    (device: ECRDevice): { notices: string[]; needsAttention: boolean } => {
      const notices: string[] = []
      const storedType = storedEcrDeviceType(device)
      if (!storedType) {
        notices.push(ecrTypeRequiredMessage(t))
      } else if (
        !isEcrDeviceAdmitted({ deviceType: storedType, admitted: device.nativeAdmitted }, admission ?? null)
      ) {
        notices.push(ecrNeedsPluginMessage(t, storedType))
      }
      const mismatch = Boolean(storedType && device.resolvedType && device.resolvedType !== storedType)
      if (mismatch) {
        notices.push(
          t('ecr.admission.savedAsCardTerminal', {
            defaultValue:
              'This looks like a fiscal cash register (RBS / ELIO) but is saved as a card terminal. Disable or remove it here, then set it up under Cash Register / Fiscal Printer.',
          })
        )
      }
      return { notices, needsAttention: notices.length > 0 }
    },
    [admission, t]
  )

  const handleRefresh = useCallback(async () => {
    setIsRefreshing(true)
    try {
      if (await fetchData()) {
        toast.success(t('ecr.refreshSuccess', 'Terminals refreshed'))
      }
    } catch {
      toast.error(t('ecr.refreshError', 'Failed to refresh'))
    } finally {
      setIsRefreshing(false)
    }
  }, [fetchData, t])

  const handleConnect = useCallback(
    async (device: ECRDevice) => {
      if (device.connectionType === 'bluetooth') {
        toast.error(t('ecr.bluetoothUnavailable', 'Bluetooth payment terminals are not available in this version. Use USB/Serial or Network (TCP).'))
        return
      }
      const deviceId = device.id
      try {
        setStatuses((prev) => ({
          ...prev,
          [deviceId]: {
            ...prev[deviceId],
            deviceId,
            state: 'connecting',
            isOnline: false,
          },
        }))
        await ecrAPI.connectDevice(deviceId)
      } catch (err) {
        toast.error(
          err instanceof Error ? err.message : t('ecr.errors.connectFailed', 'Connection failed')
        )
        setStatuses((prev) => ({
          ...prev,
          [deviceId]: {
            ...prev[deviceId],
            deviceId,
            state: 'error',
            isOnline: false,
            errorMessage: err instanceof Error ? err.message : 'Connection failed',
          },
        }))
      }
    },
    [t]
  )

  const handleDisconnect = useCallback(
    async (deviceId: string) => {
      try {
        await ecrAPI.disconnectDevice(deviceId)
        toast.success(t('ecr.disconnectSuccess', 'Terminal disconnected'))
      } catch (err) {
        toast.error(
          err instanceof Error
            ? err.message
            : t('ecr.errors.disconnectFailed', 'Disconnect failed')
        )
      }
    },
    [t]
  )

  const handleEdit = useCallback((device: ECRDevice) => {
    setEditingDevice(device)
    setSelectedDiscoveredDevice(undefined)
    setShowConfigModal(true)
  }, [])

  const handleDelete = useCallback(
    async (deviceId: string) => {
      if (!confirm(t('ecr.confirmDelete', 'Are you sure you want to delete this terminal?'))) {
        return
      }

      try {
        await ecrAPI.removeDevice(deviceId)
        setDevices((prev) => prev.filter((d) => d.id !== deviceId))
        toast.success(t('ecr.deleteSuccess', 'Terminal deleted'))
      } catch (err) {
        toast.error(
          err instanceof Error ? err.message : t('ecr.errors.deleteFailed', 'Delete failed')
        )
      }
    },
    [t]
  )

  const handleSetDefault = useCallback(
    async (deviceId: string) => {
      try {
        // First, unset any existing default
        const currentDefault = devices.find((d) => d.isDefault)
        if (currentDefault && currentDefault.id !== deviceId) {
          await ecrAPI.updateDevice(currentDefault.id, { isDefault: false })
        }

        // Set the new default
        await ecrAPI.updateDevice(deviceId, { isDefault: true })

        // Update local state
        setDevices((prev) =>
          prev.map((d) => ({
            ...d,
            isDefault: d.id === deviceId,
          }))
        )

        toast.success(t('ecr.setDefaultSuccess', 'Default terminal updated'))
      } catch (err) {
        toast.error(
          err instanceof Error
            ? err.message
            : t('ecr.errors.setDefaultFailed', 'Failed to set default')
        )
      }
    },
    [devices, t]
  )

  // A device that needs its plugin can always be switched off (never refused).
  const handleDisable = useCallback(
    async (device: ECRDevice) => {
      try {
        const updated = await ecrAPI.updateDevice(device.id, { enabled: false })
        const normalized = updated && typeof updated === 'object' ? normalizeTerminalDevice(updated) : null
        setDevices((prev) =>
          prev.map((d) =>
            d.id === device.id ? (normalized?.id === device.id ? normalized : { ...d, enabled: false }) : d
          )
        )
        if (statuses[device.id]?.state === 'connected') {
          void ecrAPI.disconnectDevice(device.id).catch(() => undefined)
        }
        toast.success(t('ecr.admission.disableSuccess', { defaultValue: 'Device disabled' }))
      } catch (err) {
        toast.error(
          err instanceof Error && err.message
            ? err.message
            : t('ecr.admission.disableFailed', { defaultValue: 'Could not disable the device' })
        )
      }
    },
    [statuses, t]
  )

  const handleDiscoveredDeviceSelect = useCallback((device: DiscoveredDevice) => {
    setShowDiscoveryModal(false)
    setEditingDevice(undefined)
    setSelectedDiscoveredDevice(device)
    setShowConfigModal(true)
  }, [])

  const handleOpenCashRegisterSetup = useCallback(() => {
    setShowDiscoveryModal(false)
    onOpenCashRegisterSetup?.()
  }, [onOpenCashRegisterSetup])

  const handleSaveDevice = useCallback(
    async (config: Omit<ECRDevice, 'id' | 'createdAt' | 'updatedAt'>) => {
      // Never saved without an explicit type; the form refuses first.
      const deviceType = storedEcrDeviceType(config)
      if (!deviceType) throw new Error(ecrTypeRequiredMessage(t))
      // Refuse before native: adding or enabling a card terminal needs its plugin.
      const previous = editingDevice
        ? { enabled: editingDevice.enabled, deviceType: editingDevice.deviceType || null }
        : null
      if (
        ecrSaveNeedsAdmission({ enabled: config.enabled, deviceType }, previous) &&
        !isEcrTypeAdmitted(await currentAdmission(), deviceType)
      ) {
        throw new Error(ecrNotAdmittedMessage(t, deviceType))
      }
      try {
        if (editingDevice) {
          // An unchanged `enabled` / type is not re-sent: native refuses them for an
          // enabled device whose type is not admitted, and a rename must stay possible.
          const updated = await ecrAPI.updateDevice(
            editingDevice.id,
            ecrDeviceUpdatePatch(config, previous!)
          )
          if (updated) {
            const normalized = normalizeTerminalDevice(updated)
            setDevices((prev) =>
              ecrDeviceSettingsSection(updated) === 'payment_terminal'
                ? prev.map((d) => (d.id === editingDevice.id ? normalized : d))
                : prev.filter((d) => d.id !== editingDevice.id)
            )
            toast.success(t('ecr.updateSuccess', 'Terminal updated'))
          }
        } else {
          // Add new device
          const newDevice = await ecrAPI.addDevice(config)
          const normalized = normalizeTerminalDevice(newDevice)
          if (ecrDeviceSettingsSection(newDevice) === 'payment_terminal') {
            setDevices((prev) => [...prev, normalized])
          }
          toast.success(t('ecr.addSuccess', 'Terminal added'))
        }
        setShowConfigModal(false)
        setEditingDevice(undefined)
        setSelectedDiscoveredDevice(undefined)
      } catch (err) {
        // Let the modal show the error; native admission refusals get the same localized text.
        const refusal = ecrAdmissionErrorMessage(t, (err as { result?: unknown })?.result, deviceType)
        throw refusal ? new Error(refusal) : err
      }
    },
    [currentAdmission, editingDevice, t]
  )

  // Calculate stats
  const stats = useMemo<TerminalStats>(() => {
    const statusList = devices
      .map((device) => statuses[device.id])
      .filter((status): status is ECRDeviceStatus => !!status)
    return {
      total: devices.length,
      connected: statusList.filter((s) => s.state === 'connected').length,
      disconnected: statusList.filter((s) => s.state === 'disconnected').length,
      error: statusList.filter((s) => s.state === 'error').length,
    }
  }, [devices, statuses])

  // Dialogs shared by the full page and the Settings embed.
  const terminalModals = (
    <>
      {/* Discovery Modal */}
      <TerminalDiscoveryModal
        isOpen={showDiscoveryModal}
        onClose={() => setShowDiscoveryModal(false)}
        onSelect={handleDiscoveredDeviceSelect}
        discoverDevices={ecrAPI.discoverDevices}
        onOpenCashRegisterSetup={onOpenCashRegisterSetup ? handleOpenCashRegisterSetup : undefined}
      />

      {/* Config Modal */}
      <TerminalConfigModal
        isOpen={showConfigModal}
        onClose={() => {
          setShowConfigModal(false)
          setEditingDevice(undefined)
          setSelectedDiscoveredDevice(undefined)
        }}
        onSave={handleSaveDevice}
        device={editingDevice}
        discoveredDevice={selectedDiscoveredDevice}
        onOpenCashRegisterSetup={
          onOpenCashRegisterSetup
            ? () => {
                setShowConfigModal(false)
                setEditingDevice(undefined)
                setSelectedDiscoveredDevice(undefined)
                onOpenCashRegisterSetup()
              }
            : undefined
        }
        notAdmittedNotice={
          admission !== undefined && !isEcrTypeAdmitted(admission, 'payment_terminal')
            ? ecrNotAdmittedMessage(t, 'payment_terminal')
            : undefined
        }
      />
    </>
  )

  // Loading state
  if (loading) {
    return (
      <div className="flex items-center justify-center py-12">
        <div className="text-center">
          <Loader2 className="w-8 h-8 animate-spin mx-auto mb-3 liquid-glass-modal-text-muted" />
          <p className="text-sm liquid-glass-modal-text-muted">
            {t('ecr.loading', 'Loading payment terminals...')}
          </p>
        </div>
      </div>
    )
  }

  // UI audit wave 7Δ: Settings → Cards & cash register. One kit group: the till's online state, the
  // configured machines (each with its own status), then Discover / Add. No Back, no page title, no
  // coloured counters; the full page below keeps its layout.
  if (embedded) {
    return (
      <section className="pos-group" data-payment-terminals-embedded>
        <header className="pos-group__head flex items-center justify-between gap-3">
          <h3 className="pos-group__title">{t('settings.paymentTerminals.cardMachines', 'Card machines')}</h3>
          <div className="flex items-center gap-3">
            <StatusLine tone={isOnline ? 'ok' : 'bad'}>
              {isOnline ? t('settings.paymentTerminals.tillOnline', 'Till online') : t('settings.paymentTerminals.tillOffline', 'Till offline')}
            </StatusLine>
            <button
              type="button"
              onClick={handleRefresh}
              disabled={isRefreshing}
              aria-label={t('ecr.refreshStatus', 'Refresh connection status')}
              className="pos-icon-btn"
            >
              <RefreshCw size={18} className={isRefreshing ? 'animate-spin' : ''} />
            </button>
          </div>
        </header>
        {devices.length === 0 ? (
          <div className="pos-row">
            <div className="pos-row__label">
              <span className="pos-row__title">{t('ecr.empty.title', 'No payment terminals')}</span>
              <span className="pos-row__help">{t('ecr.empty.description', 'Connect the bank terminal if you use a payment plugin. You can record a card payment manually without a terminal connection.')}</span>
            </div>
          </div>
        ) : (
          <div className="space-y-2 px-5 pb-2 pt-1">
            {devices.map((device) => {
              const { notices, needsAttention } = deviceNotices(device)
              return (
                <TerminalCardCompact
                  key={device.id}
                  device={device}
                  status={statuses[device.id]}
                  onConnect={() => handleConnect(device)}
                  onDisconnect={() => handleDisconnect(device.id)}
                  onEdit={() => handleEdit(device)}
                  onDelete={() => handleDelete(device.id)}
                  onSetDefault={() => handleSetDefault(device.id)}
                  notices={notices}
                  onDisable={needsAttention ? () => void handleDisable(device) : undefined}
                />
              )
            })}
          </div>
        )}
        <div className="flex flex-wrap gap-2 px-5 pb-4 pt-2">
          <button
            type="button"
            onClick={() => setShowDiscoveryModal(true)}
            className={solidButton('secondary', 'md') + ' flex-1'}
          >
            <Search size={16} />
            {t('ecr.discover', 'Discover')}
          </button>
          <button
            type="button"
            onClick={() => {
              setEditingDevice(undefined)
              setSelectedDiscoveredDevice(undefined)
              setShowConfigModal(true)
            }}
            className={solidButton('primary', 'md') + ' flex-1'}
          >
            <Plus size={16} />
            {t('ecr.addManual', 'Add Terminal')}
          </button>
        </div>
        {terminalModals}
      </section>
    )
  }

  return (
    <div className="space-y-4">
      {/* Header with Back Button */}
      <div className="flex items-center justify-between pb-3 border-b liquid-glass-modal-border">
        <button
          onClick={onBack}
          className="flex items-center gap-2 liquid-glass-modal-text active:opacity-80 transition-opacity"
        >
          <ArrowLeft size={20} />
          <span className="font-medium">{t('common.back', 'Back')}</span>
        </button>
        <div className="flex items-center gap-3">
          {/* Online Status */}
          <StatusLine tone={isOnline ? 'ok' : 'bad'}>
            {isOnline ? t('settings.paymentTerminals.tillOnline', 'Till online') : t('settings.paymentTerminals.tillOffline', 'Till offline')}
          </StatusLine>

          {/* Refresh Button - 44x44 centered glass icon button with a localized accessible name
              (was an unnamed icon-only button). No native title tooltip, no hover; active tap feedback. */}
          <button
            type="button"
            onClick={handleRefresh}
            disabled={isRefreshing}
            aria-label={t('ecr.refreshStatus', 'Refresh connection status')}
            className="inline-flex h-11 w-11 items-center justify-center rounded-xl border liquid-glass-modal-border transition active:scale-95 disabled:opacity-50"
          >
            <RefreshCw
              size={16}
              className={`liquid-glass-modal-text ${isRefreshing ? 'animate-spin' : ''}`}
            />
          </button>
        </div>
      </div>

      {/* Title */}
      <div className="flex items-center gap-3 px-1">
        <CreditCard size={24} className="shrink-0 text-green-600 dark:text-green-300" />
        <div>
          <h2 className="text-lg font-bold liquid-glass-modal-text">
            {t('settings.paymentTerminals.title', 'Payment Terminals')}
          </h2>
          <p className="text-xs liquid-glass-modal-text-muted">
            {t('settings.paymentTerminals.helpText', 'Configure ECR payment devices')}
          </p>
        </div>
      </div>

      {/* Stats Mini Cards */}
      <div className="grid grid-cols-4 gap-2">
        <MiniStatCard
          icon={CreditCard}
          value={stats.total}
          label={t('ecr.stats.total', 'Total')}
          color="yellow"
        />
        <MiniStatCard
          icon={CheckCircle}
          value={stats.connected}
          label={t('ecr.stats.connected', 'Connected')}
          color="green"
        />
        <MiniStatCard
          icon={XCircle}
          value={stats.disconnected}
          label={t('ecr.stats.disconnected', 'Disconnected')}
          color="gray"
        />
        <MiniStatCard
          icon={AlertCircle}
          value={stats.error}
          label={t('ecr.stats.error', 'Error')}
          color="red"
        />
      </div>

      {/* Configured Terminals Section */}
      <div
        className={`rounded-xl border liquid-glass-modal-border transition-all ${
          showTerminalsList ? '' : ''
        }`}
      >
        <button
          onClick={() => setShowTerminalsList(!showTerminalsList)}
          className="w-full px-4 py-3 flex items-center justify-between transition-colors liquid-glass-modal-text"
        >
          <div className="flex items-center gap-3">
            <CreditCard className="w-5 h-5 text-emerald-400" />
            <span className="font-medium">
              {t('ecr.configuredTerminals', 'Configured Terminals')}
            </span>
            {devices.length > 0 && (
              <span className="px-2 py-0.5 text-xs rounded-full bg-emerald-50 dark:bg-emerald-950 text-emerald-400">
                {devices.length}
              </span>
            )}
          </div>
          <ChevronDown
            className={`w-5 h-5 transition-transform ${showTerminalsList ? 'rotate-180' : ''}`}
          />
        </button>

        {showTerminalsList && (
          <div className="px-4 pb-4 space-y-3 border-t liquid-glass-modal-border">
            {devices.length === 0 ? (
              <div className="text-center py-6">
                <CreditCard size={36} className="mx-auto mb-3 opacity-30" />
                <p className="font-medium liquid-glass-modal-text mb-1">
                  {t('ecr.empty.title', 'No payment terminals')}
                </p>
                <p className="text-xs liquid-glass-modal-text-muted">
                  {t('ecr.empty.description', 'Connect the bank terminal if you use a payment plugin. You can record a card payment manually without a terminal connection.')}
                </p>
              </div>
            ) : (
              <div className="space-y-2 pt-3">
                {devices.map((device) => {
                  const { notices, needsAttention } = deviceNotices(device)
                  return (
                    <TerminalCardCompact
                      key={device.id}
                      device={device}
                      status={statuses[device.id]}
                      onConnect={() => handleConnect(device)}
                      onDisconnect={() => handleDisconnect(device.id)}
                      onEdit={() => handleEdit(device)}
                      onDelete={() => handleDelete(device.id)}
                      onSetDefault={() => handleSetDefault(device.id)}
                      notices={notices}
                      onDisable={needsAttention ? () => void handleDisable(device) : undefined}
                    />
                  )
                })}
              </div>
            )}
          </div>
        )}
      </div>

      {/* Action Buttons */}
      <div className="flex gap-2">
        <button
          onClick={() => setShowDiscoveryModal(true)}
          className={`flex-1 flex items-center justify-center gap-2 ${liquidGlassModalButton('secondary', 'md')}`}
        >
          <Search size={16} />
          {t('ecr.discover', 'Discover')}
        </button>
        <button
          onClick={() => {
            setEditingDevice(undefined)
            setSelectedDiscoveredDevice(undefined)
            setShowConfigModal(true)
          }}
          className={solidButton('primary', 'md') + ' flex-1'}
        >
          <Plus size={16} />
          {t('ecr.addManual', 'Add Terminal')}
        </button>
      </div>

      {terminalModals}
    </div>
  )
}

export default PaymentTerminalsSection
