export interface DiskInfo {
  name: string
  path: string
  size_bytes: number
  dev_id?: string | null
  serial?: string | null
  wwn?: string | null
  uuid?: string | null
  model?: string | null
  transport?: string | null
  by_path?: string | null
  vendor?: string | null
  rotational?: boolean | null
  removable?: boolean
  mounted?: boolean
  member_of?: string | null
  slot?: string | null
  partitions: PartitionInfo[]
  healthy: boolean
}

/// 单盘健康快照：/api/disks/health。SMART 字段在没装 smartmontools
/// 或盘不支持时保持 null，不能当成“健康”。
export interface DiskHealth {
  name: string
  path: string
  transport?: string | null
  kernel_state?: string | null
  online: boolean
  member_of?: string | null
  collector?: string | null
  smart_attempted: boolean
  smart_state?: string | null
  smart_passed?: boolean | null
  temperature_celsius?: number | null
  power_on_hours?: number | null
  reallocated_sectors?: number | null
  pending_sectors?: number | null
  uncorrectable_sectors?: number | null
  wear_used_percent?: number | null
  bad_blocks: number
  status: Severity
  issues: string[]
  evidence: string[]
  collected_at?: string | null
}

export interface PartitionInfo {
  number: number
  name: string
  path: string
  size_bytes: number
  uuid?: string | null
  part_type?: string | null
  member_of?: string | null
}

export interface ArrayMember {
  device: string
  slot?: number | null
  state: string
  role: string
}

export interface RaidArray {
  name: string
  path: string
  uuid: string
  level: string
  state: string
  degraded: number
  members: ArrayMember[]
  chunk_size?: number | null
  metadata: string
  sync_completed?: number | null
  sync_action?: string | null
  sync_speed_kib?: number | null
  sync_total_sectors?: number | null
  mismatch_count?: number | null
}

export type Severity = 'info' | 'warning' | 'critical'

export interface Diagnostic {
  array: string
  severity: Severity
  code: string
  message: string
  evidence: string[]
  recommendations: string[]
}

// 批量巡检报告：与后端 InspectionReport 同构，用于导出与健检概览。
export interface InspectionArray {
  path: string
  name: string
  level: string
  state: string
  uuid: string
  raid_disks: number
  active_members: number
  degraded: number
  sync_action: string | null
  sync_completed: number | null
  sync_eta_secs: number | null
  mismatch_count: number | null
  severity: Severity
  findings: string[]
  recommendations: string[]
}

export interface InspectionSummary {
  arrays: number
  healthy: number
  degraded: number
  syncing: number
  stalled: number
  critical: number
  warnings: number
  disks: number
  unhealthy_disks: number
}

export interface InspectionReport {
  generated_at: string
  backend: string
  summary: InspectionSummary
  arrays: InspectionArray[]
  disks: DiskHealth[]
}

export interface CommandOutput {
  stdout: string
  stderr: string
  exit_code: number
}

export interface SlotMapping {
  identity: string
  slot: string
  previous_path?: string | null
  current_path?: string | null
  status: 'unchanged' | 'path_changed' | 'slot_changed' | 'new' | 'missing'
}

export interface PartitionSpec {
  disk: string
  label: string
  size_mib: number
  type_code: string
  fs_type?: string | null
}

export interface PlannedPartition {
  disk: string
  number: number
  device: string
  label: string
  start_mib: number
  size_mib: number
  type_code: string
}

export interface PartitionPlan {
  partitions: PlannedPartition[]
  commands: string[][]
  destructive: boolean
  warnings: string[]
}

export interface RecoveryPlan {
  array: string
  feasible: boolean
  reason: string
  commands: string[][]
  verification: string[]
  warnings: string[]
}

export interface MigrationPlan {
  array: string
  from_level: string
  to_level: string
  feasible: boolean
  reason: string
  commands: string[][]
  backup_required: boolean
  rollback: string[][]
  warnings: string[]
}

export interface Capabilities {
  backend: 'system' | 'simulation'
  execution_backend: string
  features: Record<string, boolean>
  api_version: string
}

export interface AuditEvent {
  timestamp: string
  actor: string
  action: string
  target: string
  success: boolean
}

export interface UserInfo {
  username: string
  role: string
}

export interface LoginResponse {
  access_token: string
  token_type: string
  expires_in: number
  user: UserInfo
}
