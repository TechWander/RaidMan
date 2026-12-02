<script setup lang="ts">
import { computed } from 'vue'
import type { DiskInfo } from '@/api/types'
import { formatBytes } from '@/utils/format'

const props = defineProps<{ disks: DiskInfo[]; modelValue: string }>()
const emit = defineEmits<{ 'update:modelValue': [value: string] }>()

function basename(path: string): string {
  return path.split('/').pop() ?? path
}

function paths(value: string): string[] {
  return value.split(/[\s,]+/).filter(Boolean)
}

const selected = computed(() => new Set(paths(props.modelValue).map(basename)))
// 可用盘排前、已挂载盘排后（同组内物理盘优先于 loop）：列表顺序本身就是「该用哪块盘」的建议。
const ordered = computed(() =>
  [...props.disks].sort(
    (left, right) =>
      Number(left.mounted) - Number(right.mounted) ||
      Number(left.transport === 'loop') - Number(right.transport === 'loop'),
  ),
)

function toggle(disk: DiskInfo): void {
  // 已挂载的盘（包括系统盘所在物理盘）不能直接写 md 元数据，按钮也不响应。
  if (disk.mounted) return
  const chosen = paths(props.modelValue)
  const index = chosen.findIndex((item) => basename(item) === disk.name)
  if (index >= 0) chosen.splice(index, 1)
  else chosen.push(disk.path)
  emit('update:modelValue', chosen.join('\n'))
}

function media(disk: DiskInfo): string {
  if (disk.mounted) return '已挂载'
  if (disk.transport === 'loop') return 'loop 镜像'
  if (disk.rotational === false) return 'SSD'
  if (disk.rotational === true) return 'HDD'
  return '介质未知'
}
</script>

<template>
  <div class="chip-grid">
    <button
      v-for="disk in ordered"
      :key="disk.name"
      type="button"
      class="disk-chip"
      :class="{ on: selected.has(disk.name), virtual: disk.transport === 'loop', busy: disk.mounted }"
      :disabled="disk.mounted"
      :title="`${disk.path} · ${disk.model || disk.serial || disk.by_path || '无型号标识'}`"
      @click="toggle(disk)"
    >
      <strong>{{ disk.name }}</strong>
      <span>{{ formatBytes(disk.size_bytes) }}</span>
      <small>{{ disk.transport }} · {{ media(disk) }}</small>
    </button>
    <span v-if="!ordered.length" class="disk-empty">未检测到空闲磁盘，可在下方手动填写设备路径。</span>
  </div>
</template>
