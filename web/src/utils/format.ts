import type { CommandOutput, RaidArray } from '@/api/types'

export function formatBytes(bytes: number | null | undefined): string {
  if (bytes == null) return '—'
  if (bytes === 0) return '0 B'
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB']
  const index = Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), units.length - 1)
  const value = bytes / 1024 ** index
  return `${value.toFixed(index === 0 ? 0 : value >= 100 ? 0 : 1)} ${units[index]}`
}

export function formatDate(value: string | null | undefined): string {
  if (!value) return '—'
  const date = new Date(value)
  if (Number.isNaN(date.getTime())) return value
  return new Intl.DateTimeFormat('zh-CN', {
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
  }).format(date)
}

export function splitDevices(value: string): string[] {
  return value
    .split(/[\s,]+/)
    .map((item) => item.trim())
    .filter(Boolean)
}

// 与 core::model::RaidArray::sync_eta_secs 相同的换算：百分比进度 + 总扇区 + KiB/s → 剩余秒数
export function syncEtaSeconds(
  array: Pick<RaidArray, 'sync_completed' | 'sync_speed_kib' | 'sync_total_sectors'>,
): number | null {
  const percent = array.sync_completed
  const speed = array.sync_speed_kib
  const total = array.sync_total_sectors
  if (percent == null || !speed || speed <= 0 || !total || total === 0) return null
  if (!(percent >= 0 && percent < 100)) return null
  const remainingSectors = (total * (100 - percent)) / 100
  const remainingKib = (remainingSectors * 512) / 1024
  return Math.max(0, Math.floor(remainingKib / speed))
}

// 与 core::operations::format_duration 相同的人话时长
export function formatEta(seconds: number | null | undefined): string {
  if (seconds == null || !Number.isFinite(seconds) || seconds <= 0) return '—'
  const minutes = Math.floor(seconds / 60)
  if (minutes >= 60) {
    const hours = Math.floor(minutes / 60)
    const rest = minutes % 60
    return rest > 0 ? `${hours} 小时 ${rest} 分钟` : `${hours} 小时`
  }
  if (minutes > 0) return `${minutes} 分钟`
  return `${seconds} 秒`
}

export function arrayTone(state: string, degraded: number): 'success' | 'warning' | 'danger' | 'neutral' {
  const normalized = state.toLowerCase()
  if (degraded > 0 || normalized.includes('degraded')) return 'danger'
  if (normalized.includes('resync') || normalized.includes('recover') || normalized.includes('reshape')) return 'warning'
  if (normalized.includes('active') || normalized.includes('clean')) return 'success'
  return 'neutral'
}

export function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

export function commandText(args: string[]): string {
  return args.map((arg) => (/\s/.test(arg) ? JSON.stringify(arg) : arg)).join(' ')
}

export function commandOutputText(output: CommandOutput): string {
  return [output.stdout, output.stderr].filter(Boolean).join('\n') || `退出码 ${output.exit_code}`
}

export function assertCommandSuccess(output: CommandOutput): void {
  if (output.exit_code !== 0) {
    const detail = output.stderr.trim() || output.stdout.trim() || '未提供输出'
    throw new Error(`mdadm 退出码 ${output.exit_code}: ${detail}`)
  }
}
