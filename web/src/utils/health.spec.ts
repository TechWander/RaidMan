import { describe, expect, it } from 'vitest'
import type { DiskHealth, DiskInfo } from '@/api/types'
import {
  diskHealthLabel,
  healthMetrics,
  healthSummary,
  healthTone,
  kernelStateText,
  smartNote,
  smartSummary,
} from '@/utils/health'

function health(overrides: Partial<DiskHealth> = {}): DiskHealth {
  return {
    name: 'sda',
    path: '/dev/sda',
    transport: 'sata',
    kernel_state: 'running',
    online: true,
    collector: '/usr/sbin/smartctl',
    smart_attempted: true,
    smart_state: 'PASSED',
    smart_passed: true,
    bad_blocks: 0,
    status: 'info',
    issues: [],
    evidence: [],
    ...overrides,
  }
}

function disk(overrides: Partial<DiskInfo> = {}): DiskInfo {
  return {
    name: 'loop0',
    path: '/dev/loop0',
    size_bytes: 1024,
    transport: 'loop',
    partitions: [],
    healthy: true,
    ...overrides,
  }
}

describe('硬盘健康显示', () => {
  it('区分“SMART 通过”与“没装采集器”', () => {
    expect(smartSummary(health({ smart_passed: true }))).toContain('SMART 通过')
    expect(smartSummary(health({ collector: null, smart_passed: null, smart_state: null })))
      .toBe('未安装 smartmontools')
    expect(smartSummary(health({ smart_attempted: false, smart_passed: null, smart_state: null })))
      .toBe('虚拟盘不采集 SMART')
    expect(smartSummary(health({ smart_passed: false, smart_state: 'FAILED' })))
      .toContain('未通过')
    // 采集器在但盘不支持时，要把 smartctl 的原因带出来，别只显示“没结论”。
    expect(smartSummary(health({ smart_passed: null, smart_state: null })))
      .toBe('SMART 未返回结论')
    expect(smartNote(health({ evidence: ['smart_note=/dev/vda: Unable to detect device type'] })))
      .toBe('/dev/vda: Unable to detect device type')
    expect(smartNote(health())).toBe('')
    // virtio 等没有 device/state 的盘要能说清，不能留空白。
    expect(kernelStateText(health({ kernel_state: 'running' }))).toBe('running')
    expect(kernelStateText(health({ kernel_state: null }))).toBe('无 state · 在线')
    expect(kernelStateText(health({ kernel_state: null, online: false }))).toBe('无 state · 离线')
  })

  it('只拼接已采到的指标，缺失时给出占位', () => {
    expect(healthMetrics(health({ temperature_celsius: 41, power_on_hours: 8000, pending_sectors: 3, bad_blocks: 2 })))
      .toBe('41°C · 通电 8000h · 待映射 3 · md 坏块 2')
    expect(healthMetrics(health({ reallocated_sectors: 0, uncorrectable_sectors: 0 })))
      .toBe('重映射 0 · 不可修复 0')
  })

  it('巡检摘要按异常盘计数并在缺采集器时说明', () => {
    const ok = health()
    const bad = health({ name: 'sdb', status: 'critical', issues: ['SMART 自检未通过'] })
    expect(healthSummary([ok, bad], 3)).toContain('2/3 块物理盘')
    expect(healthSummary([ok, bad], 3)).toContain('1 块需处理')
    expect(healthSummary([health({ collector: null, smart_passed: null, smart_state: null })], 1))
      .toContain('未安装 smartmontools')
  })

  it('磁盘卡片结论不回退成“健康”：无采集记录时说明原因', () => {
    expect(diskHealthLabel(disk(), undefined)).toBe('虚拟盘')
    expect(diskHealthLabel(disk({ name: 'sda', transport: 'sata' }), undefined)).toBe('未采集')
    expect(diskHealthLabel(disk({ name: 'sda', transport: 'sata' }), health())).toBe('健康')
    expect(diskHealthLabel(disk({ name: 'sda', transport: 'sata' }), health({ smart_passed: null, smart_state: null })))
      .toBe('内核正常')
    expect(diskHealthLabel(disk({ name: 'sda', transport: 'sata' }), health({ status: 'critical', issues: ['a', 'b'] })))
      .toBe('2 项异常')
    expect(healthTone(health({ status: 'critical' }))).toBe('danger')
  })
})
