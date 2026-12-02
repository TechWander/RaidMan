import { describe, expect, it } from 'vitest'
import {
  arrayTone,
  assertCommandSuccess,
  commandOutputText,
  formatBytes,
  formatEta,
  splitDevices,
  syncEtaSeconds,
} from '@/utils/format'

describe('展示格式化', () => {
  it('按二进制单位格式化容量', () => {
    expect(formatBytes(0)).toBe('0 B')
    expect(formatBytes(1024)).toBe('1.0 KiB')
    expect(formatBytes(1024 ** 4)).toBe('1.0 TiB')
  })

  it('解析整盘与分区成员列表', () => {
    expect(splitDevices('/dev/sda, /dev/sdb1\n/dev/nvme0n1p1')).toEqual([
      '/dev/sda', '/dev/sdb1', '/dev/nvme0n1p1',
    ])
  })

  it('按阵列状态选择颜色语义', () => {
    expect(arrayTone('active, clean', 0)).toBe('success')
    expect(arrayTone('active, degraded', 1)).toBe('danger')
    expect(arrayTone('active, resyncing', 0)).toBe('warning')
  })

  it('非零退出码不会被当作成功', () => {
    const output = { stdout: '', stderr: 'device busy', exit_code: 1 }
    expect(commandOutputText(output)).toBe('device busy')
    expect(() => assertCommandSuccess(output)).toThrow('mdadm 退出码 1')
    expect(() => assertCommandSuccess({ stdout: 'ok', stderr: '', exit_code: 0 })).not.toThrow()
  })

  it('按内核速度与总扇区估算同步剩余时间', () => {
    const array = { sync_completed: 37.5, sync_speed_kib: 8000, sync_total_sectors: 1_000_000 }
    const eta = syncEtaSeconds(array)
    expect(eta).toBe(Math.floor((1_000_000 * 62.5 / 100 * 512 / 1024) / 8000))
    expect(syncEtaSeconds({ ...array, sync_completed: 100 })).toBeNull()
    expect(syncEtaSeconds({ ...array, sync_speed_kib: 0 })).toBeNull()
    expect(syncEtaSeconds({ ...array, sync_total_sectors: null })).toBeNull()
  })

  it('按分钟与小时格式化剩余时间', () => {
    expect(formatEta(null)).toBe('—')
    expect(formatEta(45)).toBe('45 秒')
    expect(formatEta(300)).toBe('5 分钟')
    expect(formatEta(7200)).toBe('2 小时')
    expect(formatEta(7320)).toBe('2 小时 2 分钟')
  })
})
