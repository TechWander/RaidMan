import type { DiskHealth, DiskInfo } from '@/api/types'

export type HealthTone = 'success' | 'warning' | 'danger' | 'info'

// SMART 字段为 null 表示"没采到"，与"采到且正常"必须区分显示，
// 否则缺 smartmontools 的机器会看起来像全部健康。
export function smartSummary(health: DiskHealth): string {
  if (health.smart_passed === true) return `SMART 通过${health.smart_state ? `（${health.smart_state}）` : ''}`
  if (health.smart_passed === false) return `SMART 未通过（${health.smart_state || 'FAILED'}）`
  if (!health.collector) return '未安装 smartmontools'
  if (!health.smart_attempted) return '虚拟盘不采集 SMART'
  if (health.smart_state) return `SMART ${health.smart_state}`
  return 'SMART 未返回结论'
}

export function healthTone(health: DiskHealth): HealthTone {
  if (health.status === 'critical') return 'danger'
  if (health.status === 'warning') return 'warning'
  return 'success'
}

export function healthConclusion(health: DiskHealth): string {
  if (health.issues.length) return health.issues[0]
  return health.online ? '内核在线，无健康告警' : '内核未标记为在线'
}

export function healthMetrics(health: DiskHealth): string {
  const parts: string[] = []
  if (health.temperature_celsius != null) parts.push(`${health.temperature_celsius}°C`)
  if (health.power_on_hours != null) parts.push(`通电 ${health.power_on_hours}h`)
  if (health.wear_used_percent != null) parts.push(`寿命已用 ${health.wear_used_percent}%`)
  if (health.reallocated_sectors != null) parts.push(`重映射 ${health.reallocated_sectors}`)
  if (health.pending_sectors != null) parts.push(`待映射 ${health.pending_sectors}`)
  if (health.uncorrectable_sectors != null) parts.push(`不可修复 ${health.uncorrectable_sectors}`)
  if (health.bad_blocks) parts.push(`md 坏块 ${health.bad_blocks}`)
  return parts.join(' · ') || '—'
}

// 表格列宽有限，“无 state 属性”折成三行反而读不清，缩成最短说法。
export function kernelStateText(health: DiskHealth): string {
  if (health.kernel_state) return health.kernel_state
  return health.online ? '无 state · 在线' : '无 state · 离线'
}

/// 采集失败原因（后端从 smartctl.messages 取回），没有则空串。
export function smartNote(health: DiskHealth): string {
  const marker = 'smart_note='
  const entry = health.evidence.find((item) => item.startsWith(marker))
  return entry ? entry.slice(marker.length) : ''
}

/// 磁盘卡片用的精简结论：无采集记录时说明原因，不显示成"健康"。
export function diskHealthLabel(disk: DiskInfo, health: DiskHealth | undefined): string {
  if (!health) return disk.transport === 'loop' ? '虚拟盘' : '未采集'
  if (health.issues.length) return health.issues.length > 1 ? `${health.issues.length} 项异常` : healthConclusion(health)
  return health.smart_passed === true ? '健康' : '内核正常'
}

export function diskHealthTone(disk: DiskInfo, health: DiskHealth | undefined): HealthTone {
  if (!health) return disk.transport === 'loop' ? 'info' : 'warning'
  return healthTone(health)
}

/// 巡检面板副标题：一句话交代采集器、时间与异常盘数。
export function healthSummary(health: DiskHealth[], physicalDisks: number): string {
  const collector = health.find((item) => item.collector)?.collector
  const issues = health.filter((item) => item.status !== 'info').length
  const scope = `${health.length}/${physicalDisks} 块物理盘`
  if (!collector) return `${scope} · 未安装 smartmontools，只显示内核信号${issues ? ` · ${issues} 块需处理` : ''}`
  return `${scope} · 采集器 ${collector}${issues ? ` · ${issues} 块需处理` : ' · 无异常'}`
}
