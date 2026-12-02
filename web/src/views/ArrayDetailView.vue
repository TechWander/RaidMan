<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { api } from '@/api'
import type { ManageInput } from '@/api'
import type { CommandOutput, Diagnostic, RaidArray } from '@/api/types'
import PageHeader from '@/components/PageHeader.vue'
import StatusBadge from '@/components/StatusBadge.vue'
import Modal from '@/components/Modal.vue'
import {
  arrayTone,
  assertCommandSuccess,
  commandOutputText,
  errorMessage,
  formatBytes,
  formatEta,
  splitDevices,
  syncEtaSeconds,
} from '@/utils/format'

const route = useRoute()
const router = useRouter()
const array = ref<RaidArray | null>(null)
const diagnostics = ref<Diagnostic[]>([])
const loading = ref(true)
const busy = ref(false)
const error = ref('')
const output = ref('')
const showOutput = ref(false)

const manageForm = reactive<{ action: ManageInput['action']; device: string; replacement: string }>({
  action: 'add', device: '', replacement: '',
})
const growForm = reactive({
  size: '', level: '', raid_devices: undefined as number | undefined, devices: '',
  backup_file: '', continue_reshape: false, assume_clean: false,
})

async function refresh(): Promise<void> {
  loading.value = true
  try {
    const name = String(route.params.name)
    const result = await api.arrayDiagnostics(name)
    array.value = result.array
    diagnostics.value = result.diagnostics
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    loading.value = false
  }
}

async function run(action: () => Promise<CommandOutput>): Promise<void> {
  busy.value = true
  error.value = ''
  try {
    const result = await action()
    assertCommandSuccess(result)
    output.value = commandOutputText(result)
    showOutput.value = true
    await refresh()
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    busy.value = false
  }
}

async function manage(): Promise<void> {
  if (!array.value) return
  const needsDevice = !['readonly', 'readwrite'].includes(manageForm.action)
  if (needsDevice && !manageForm.device.trim()) {
    error.value = '当前操作需要指定成员设备。'
    return
  }
  if (manageForm.action === 'replace' && !manageForm.replacement.trim()) {
    error.value = '替换操作需要指定新磁盘。'
    return
  }
  if (['fail', 'remove'].includes(manageForm.action) && !window.confirm(`确认对 ${manageForm.device} 执行 ${manageForm.action}？`)) return
  await run(() => api.manage(array.value!.name, {
    action: manageForm.action,
    device: needsDevice ? manageForm.device.trim() : undefined,
    replacement: manageForm.action === 'replace' ? manageForm.replacement.trim() : undefined,
  }))
}

async function grow(): Promise<void> {
  if (!array.value) return
  if (!window.confirm('扩容/重塑会显著增加 I/O，并可能无法无损回滚。是否继续？')) return
  await run(() => api.grow(array.value!.name, {
    size: growForm.size || undefined,
    level: growForm.level || undefined,
    raid_devices: growForm.raid_devices,
    devices: splitDevices(growForm.devices),
    backup_file: growForm.backup_file || undefined,
    continue_reshape: growForm.continue_reshape,
    assume_clean: growForm.assume_clean,
  }))
}

onMounted(refresh)

// 同步/重塑进度卡片：动作 + 速度 + ETA 与后端诊断保持同语义
const syncMetric = computed<{ value: string; note: string }>(() => {
  const current = array.value
  if (!current) return { value: '—', note: '' }
  const action = current.sync_action ?? ''
  const syncing = ['recover', 'resync', 'reshape', 'check', 'repair'].includes(action)
    || (!action && ['resync', 'rebuild', 'reshape', 'recover', 'check', 'delayed']
      .some((word) => current.state.toLowerCase().includes(word)))
  if (!syncing) {
    const mismatch = current.mismatch_count ?? 0
    const note = mismatch > 0
      ? `mismatch_cnt ${mismatch}（建议低负载时段 repair）`
      : `Chunk ${current.chunk_size || '默认'}`
    return { value: `${(current.sync_completed ?? 100).toFixed(1)}%`, note }
  }
  const value = current.sync_completed != null && current.sync_completed < 100
    ? `${current.sync_completed.toFixed(1)}%`
    : '进行中'
  const parts: string[] = [`动作 ${action || current.state}`]
  if (current.sync_speed_kib) parts.push(`${formatBytes(current.sync_speed_kib * 1024)}/s`)
  const eta = syncEtaSeconds(current)
  if (eta != null) parts.push(`剩余约 ${formatEta(eta)}`)
  else if (current.sync_completed == null) parts.push('进度暂不可用')
  return { value, note: parts.join(' · ') }
})
</script>

<template>
  <PageHeader :title="array?.name || '阵列详情'" :subtitle="array?.path || '正在读取阵列信息…'">
    <template #actions>
      <button class="btn" @click="refresh">刷新</button>
      <button class="btn" @click="router.push('/recovery')">恢复计划</button>
      <button class="btn primary" @click="router.push('/migration')">在线迁移</button>
    </template>
  </PageHeader>

  <div v-if="error" class="alert error">{{ error }}</div>
  <div v-if="loading" class="loading skeleton">正在读取阵列与诊断信息…</div>
  <template v-else-if="array">
    <div class="notice" :class="array.degraded ? 'danger' : 'info'" style="margin-bottom:20px">
      <strong>{{ array.degraded ? '阵列已降级' : '阵列状态检查' }}</strong><br />
      {{ array.degraded ? '冗余已下降。请尽快备份、定位故障盘并添加健康替代盘。' : `当前状态：${array.state}。执行任何破坏性操作前请确认备份。` }}
    </div>

    <section class="metrics">
      <article class="card metric"><div class="metric-label">RAID 级别</div><div class="metric-value">{{ array.level.toUpperCase() }}</div><div class="metric-note">元数据 {{ array.metadata }}</div></article>
      <article class="card metric"><div class="metric-label">成员数量</div><div class="metric-value">{{ array.members.length }}</div><div class="metric-note">降级计数 {{ array.degraded }}</div></article>
      <article class="card metric"><div class="metric-label">同步进度</div><div class="metric-value">{{ syncMetric.value }}</div><div class="metric-note">{{ syncMetric.note }}</div></article>
      <article class="card metric"><div class="metric-label">阵列状态</div><div class="metric-value metric-badge"><StatusBadge :tone="arrayTone(array.state, array.degraded)">{{ array.state }}</StatusBadge></div><div class="metric-note mono">{{ array.uuid }}</div></article>
    </section>

    <div class="two-column">
      <div class="stack">
        <section class="card">
          <header class="card-header"><div><h2>成员设备</h2><p>成员可以是整盘或分区</p></div><button class="btn small" @click="run(() => api.examine(array!.name))">Examine</button></header>
          <div class="table-wrap"><table><thead><tr><th>槽位</th><th>设备</th><th>角色</th><th>状态</th></tr></thead><tbody>
            <tr v-for="member in array.members" :key="member.device"><td>{{ member.slot ?? '—' }}</td><td class="mono">{{ member.device }}</td><td>{{ member.role }}</td><td><StatusBadge :tone="member.state.includes('faulty') ? 'danger' : member.state.includes('spare') ? 'warning' : 'success'">{{ member.state }}</StatusBadge></td></tr>
          </tbody></table></div>
        </section>

        <section class="card">
          <header class="card-header"><div><h2>故障诊断</h2><p>规则引擎输出的证据与建议</p></div></header>
          <div class="card-body diagnostic-list">
            <article v-for="item in diagnostics" :key="item.code" class="diagnostic">
              <span class="health-symbol" :class="item.severity">{{ item.severity === 'critical' ? '!' : item.severity === 'warning' ? '!' : '✓' }}</span>
              <div><h3>{{ item.message }}</h3><p><span class="code">{{ item.code }}</span></p><ul><li v-for="evidence in item.evidence" :key="evidence">{{ evidence }}</li></ul><ul><li v-for="recommendation in item.recommendations" :key="recommendation">{{ recommendation }}</li></ul></div>
              <StatusBadge :tone="item.severity === 'critical' ? 'danger' : item.severity === 'warning' ? 'warning' : 'success'">{{ item.severity }}</StatusBadge>
            </article>
          </div>
        </section>
      </div>

      <div class="stack">
        <section class="card"><header class="card-header"><div><h2>成员管理</h2><p>--manage 对等操作</p></div></header><div class="card-body">
          <div class="form-grid">
            <div class="field full"><label>操作</label><select v-model="manageForm.action"><option value="add">添加磁盘 (--add)</option><option value="remove">移除磁盘 (--remove)</option><option value="fail">标记故障 (--fail)</option><option value="replace">替换磁盘 (--replace)</option><option value="readd">重新添加 (--re-add)</option><option value="readonly">只读模式</option><option value="readwrite">读写模式</option></select></div>
            <div class="field full"><label>目标设备</label><input v-model="manageForm.device" :disabled="['readonly','readwrite'].includes(manageForm.action)" placeholder="/dev/sdc" /></div>
            <div v-if="manageForm.action === 'replace'" class="field full"><label>替代设备</label><input v-model="manageForm.replacement" placeholder="/dev/sdd" /></div>
          </div>
          <div class="form-actions"><button class="btn primary block" :disabled="busy" @click="manage">执行管理操作</button></div>
        </div></section>

        <section class="card"><header class="card-header"><div><h2>扩容 / Reshape</h2><p>--grow 对等操作</p></div></header><div class="card-body">
          <div class="form-grid">
            <div class="field"><label>目标容量</label><input v-model="growForm.size" placeholder="如 max / 8G" /></div>
            <div class="field"><label>目标级别</label><input v-model="growForm.level" placeholder="留空表示不变" /></div>
            <div class="field"><label>RAID 设备数</label><input v-model.number="growForm.raid_devices" type="number" min="1" /></div>
            <div class="field"><label>新增成员</label><input v-model="growForm.devices" placeholder="/dev/sdd" /></div>
            <div class="field full"><label>备份文件</label><input v-model="growForm.backup_file" placeholder="/root/md-backup" /></div>
            <div class="field full"><label>执行选项</label><div class="checkbox-row">
              <label class="checkbox-field"><input v-model="growForm.continue_reshape" type="checkbox" /> --continue</label>
              <label class="checkbox-field"><input v-model="growForm.assume_clean" type="checkbox" /> --assume-clean</label>
            </div></div>
          </div>
          <div class="form-actions"><button class="btn primary block" :disabled="busy" @click="grow">执行 Grow</button></div>
        </div></section>
      </div>
    </div>
  </template>

  <Modal v-if="showOutput" title="命令执行结果" wide @close="showOutput = false"><pre class="terminal">{{ output }}</pre></Modal>
</template>
