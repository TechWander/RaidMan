import type {
  AuditEvent,
  Capabilities,
  CommandOutput,
  Diagnostic,
  DiskHealth,
  DiskInfo,
  InspectionReport,
  LoginResponse,
  MigrationPlan,
  PartitionPlan,
  PartitionSpec,
  RaidArray,
  RecoveryPlan,
  SlotMapping,
  UserInfo,
} from './types'

const baseUrl = (import.meta.env.VITE_API_BASE_URL || '/api').replace(/\/$/, '')
const tokenKey = 'raidman.access_token'

export class ApiError extends Error {
  constructor(
    message: string,
    public status: number,
    public code?: string,
  ) {
    super(message)
    this.name = 'ApiError'
  }
}

export function getToken(): string | null {
  return localStorage.getItem(tokenKey)
}

export function setToken(token: string | null): void {
  if (token) localStorage.setItem(tokenKey, token)
  else localStorage.removeItem(tokenKey)
}

async function request<T>(path: string, options: RequestInit = {}): Promise<T> {
  const token = getToken()
  const headers = new Headers(options.headers)
  headers.set('Accept', 'application/json')
  if (options.body && !headers.has('Content-Type')) headers.set('Content-Type', 'application/json')
  if (token) headers.set('Authorization', `Bearer ${token}`)

  const response = await fetch(`${baseUrl}${path}`, { ...options, headers })
  if (response.status === 204) return undefined as T

  const contentType = response.headers.get('content-type') || ''
  const payload = contentType.includes('application/json')
    ? await response.json()
    : await response.text()

  if (!response.ok) {
    if (response.status === 401) window.dispatchEvent(new Event('raidman:unauthorized'))
    const detail = payload?.error
    throw new ApiError(
      detail?.message || `请求失败（HTTP ${response.status}）`,
      response.status,
      detail?.code,
    )
  }
  return payload as T
}

function post<T>(path: string, body: unknown): Promise<T> {
  return request<T>(path, { method: 'POST', body: JSON.stringify(body) })
}

export interface CreateArrayInput {
  array: string
  level: string
  devices: string[]
  metadata?: string
  chunk_size?: string
  layout?: string
  name?: string
  bitmap?: string
  assume_clean?: boolean
  run?: boolean
  force?: boolean
}

export interface ManageInput {
  action: 'add' | 'remove' | 'fail' | 'replace' | 'readd' | 'readonly' | 'readwrite'
  device?: string
  replacement?: string
}

export interface GrowInput {
  size?: string
  level?: string
  raid_devices?: number
  chunk_size?: string
  layout?: string
  bitmap?: string
  backup_file?: string
  devices?: string[]
  continue_reshape?: boolean
  assume_clean?: boolean
}

export interface RecoveryInput {
  array: string
  replacement?: string
  verify_only?: boolean
}

export interface MigrationInput {
  array: string
  target_level: string
  additional_disks?: string[]
  backup_file?: string
}

export const api = {
  login: (username: string, password: string) =>
    post<LoginResponse>('/auth/login', { username, password }),
  me: () => request<UserInfo>('/auth/me'),
  logout: () => post<{ message: string }>('/auth/logout', {}),
  capabilities: () => request<Capabilities>('/capabilities'),
  arrays: () => request<RaidArray[]>('/arrays'),
  array: (name: string) => request<RaidArray>(`/arrays/${encodeURIComponent(name)}`),
  createArray: (input: CreateArrayInput) => post<CommandOutput>('/arrays/create', input),
  assemble: (input: Record<string, unknown>) => post<CommandOutput>('/arrays/assemble', input),
  build: (input: Record<string, unknown>) => post<CommandOutput>('/arrays/build', input),
  examine: (name: string, device?: string) =>
    request<CommandOutput>(`/arrays/${encodeURIComponent(name)}/examine${device ? `?device=${encodeURIComponent(device)}` : ''}`),
  stop: (name: string, force = false) =>
    post<CommandOutput>(`/arrays/${encodeURIComponent(name)}/stop`, { force }),
  manage: (name: string, input: ManageInput) =>
    post<CommandOutput>(`/arrays/${encodeURIComponent(name)}/manage`, input),
  grow: (name: string, input: GrowInput) =>
    post<CommandOutput>(`/arrays/${encodeURIComponent(name)}/grow`, input),
  rawExecute: (args: string[]) => post<CommandOutput>('/mdadm/execute', { args }),
  disks: () => request<DiskInfo[]>('/disks'),
  // refresh=true 跳过后端 120s 缓存，强制重跑 smartctl。
  diskHealth: (refresh = false) =>
    request<DiskHealth[]>(`/disks/health${refresh ? '?refresh=1' : ''}`),
  diagnostics: () => request<Diagnostic[]>('/diagnostics'),
  // 一次拉全部阵列 + 盘健康汇总，用于导出巡检报告。
  inspectionReport: () => request<InspectionReport>('/report'),
  arrayDiagnostics: (name: string) =>
    request<{ array: RaidArray; diagnostics: Diagnostic[] }>(
      `/arrays/${encodeURIComponent(name)}/diagnostics`,
    ),
  slots: () => request<SlotMapping[]>('/slots'),
  reconcileSlots: () => post<SlotMapping[]>('/slots/reconcile', {}),
  bindSlot: (selector: string, slot: string) => post('/slots/bind', { selector, slot }),
  resolveSlot: (selector: string) =>
    request<DiskInfo>(`/slots/resolve?selector=${encodeURIComponent(selector)}`),
  partitionPlan: (specs: PartitionSpec[]) => post<PartitionPlan>('/partitions/plan', specs),
  partitionApply: (specs: PartitionSpec[], confirm_destructive: boolean, wipe_signatures: boolean) =>
    post<CommandOutput[]>('/partitions/apply', { specs, confirm_destructive, wipe_signatures }),
  recoveryPlan: (input: RecoveryInput) => post<RecoveryPlan>('/recovery/plan', input),
  executeRecovery: (input: RecoveryInput) => post<CommandOutput[]>('/recovery/execute', input),
  migrationPlan: (input: MigrationInput) => post<MigrationPlan>('/migrations/plan', input),
  executeMigration: (input: MigrationInput) => post<CommandOutput[]>('/migrations/execute', input),
  audit: () => request<AuditEvent[]>('/audit'),
}
