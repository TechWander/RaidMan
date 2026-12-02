<script setup lang="ts">
import { onMounted, reactive, ref } from 'vue'
import { api } from '@/api'
import type { MigrationPlan, RaidArray } from '@/api/types'
import PageHeader from '@/components/PageHeader.vue'
import StatusBadge from '@/components/StatusBadge.vue'
import EmptyState from '@/components/EmptyState.vue'
import { assertCommandSuccess, commandOutputText, commandText, errorMessage, splitDevices } from '@/utils/format'

const arrays = ref<RaidArray[]>([])
const form = reactive({ array: '', target_level: 'raid5', additional_disks: '', backup_file: '' })
const plan = ref<MigrationPlan | null>(null)
const loading = ref(true)
const busy = ref(false)
const error = ref('')
const success = ref('')
const confirmed = ref(false)
const output = ref('')

async function loadArrays(): Promise<void> {
  try {
    arrays.value = await api.arrays()
    if (!form.array && arrays.value.length) form.array = arrays.value[0].name
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    loading.value = false
  }
}

async function createPlan(): Promise<void> {
  busy.value = true
  error.value = ''
  plan.value = null
  confirmed.value = false
  try {
    plan.value = await api.migrationPlan({
      array: form.array,
      target_level: form.target_level,
      additional_disks: splitDevices(form.additional_disks),
      backup_file: form.backup_file || undefined,
    })
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    busy.value = false
  }
}

async function execute(): Promise<void> {
  if (!plan.value || !confirmed.value) return
  if (!window.confirm('在线迁移会触发长时间 reshape。请确认备份、供电稳定，并避免其他阵列维护操作。是否继续？')) return
  busy.value = true
  error.value = ''
  try {
    const results = await api.executeMigration({
      array: form.array,
      target_level: form.target_level,
      additional_disks: splitDevices(form.additional_disks),
      backup_file: form.backup_file || undefined,
    })
    results.forEach(assertCommandSuccess)
    output.value = results.map(commandOutputText).join('\n')
    success.value = '迁移命令已提交，请持续观察同步/重塑进度直至 clean。'
    confirmed.value = false
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    busy.value = false
  }
}

onMounted(loadArrays)
</script>

<template>
  <PageHeader title="阵列迁移" subtitle="在线执行内核支持的级别与设备数重塑；不支持的组合会被明确拒绝。">
    <template #actions><button class="btn" @click="loadArrays">刷新阵列</button></template>
  </PageHeader>
  <div v-if="error" class="alert error">{{ error }}</div>
  <div v-if="success" class="alert success">{{ success }}</div>
  <EmptyState v-if="!loading && !arrays.length" title="没有可迁移的阵列" message="创建或装配阵列后，可在线变更 RAID 级别。" />
  <div v-else class="two-column">
    <section class="card"><header class="card-header"><div><h2>迁移参数</h2><p>目标级别与新增成员</p></div></header><div class="card-body">
      <div class="form-grid">
        <div class="field full"><label>源阵列</label><select v-model="form.array"><option v-for="array in arrays" :key="array.uuid" :value="array.name">{{ array.name }} · {{ array.level.toUpperCase() }} · {{ array.members.length }} 块</option></select></div>
        <div class="field"><label>目标级别</label><select v-model="form.target_level"><option value="raid0">RAID0</option><option value="raid1">RAID1</option><option value="raid5">RAID5</option><option value="raid6">RAID6</option></select></div>
        <div class="field"><label>新增磁盘</label><input v-model="form.additional_disks" placeholder="/dev/sdd /dev/sde" /></div>
        <div class="field full"><label>内核 reshape 备份文件</label><input v-model="form.backup_file" placeholder="/root/md-migration-backup" /></div>
      </div>
      <div class="form-actions"><button class="btn primary block" :disabled="busy || !form.array" @click="createPlan">生成迁移计划</button></div>
      <div class="notice warning" style="margin-top:18px">迁移期间不要断电或强制停止阵列。RAID0 不具备数据恢复能力，降低冗余级别前必须完成独立备份。</div>
      <div class="notice info" style="margin-top:12px">Linux md 不支持 RAID1 → RAID5 在线 reshape。此类转换请先备份，再采用离线复制迁移；本工具不会下发必然失败的命令。</div>
    </div></section>

    <section class="card"><header class="card-header"><div><h2>在线迁移计划</h2><p>备份、回滚与风险提示</p></div><StatusBadge v-if="plan" :tone="plan.feasible ? 'success' : 'danger'">{{ plan.feasible ? '可执行' : '不可执行' }}</StatusBadge></header><div class="card-body">
      <EmptyState v-if="!plan" title="尚未生成计划" message="选择源阵列、目标级别和必要新增磁盘。" />
      <template v-else>
        <p class="page-subtitle">{{ plan.reason }}</p>
        <div v-for="warning in plan.warnings" :key="warning" class="notice warning" style="margin-top:12px">{{ warning }}</div>
        <div class="plan-view"><div v-for="(command, index) in plan.commands" :key="index" class="command-line"><span>$</span><code>mdadm {{ commandText(command) }}</code></div></div>
        <template v-if="plan.rollback.length"><h3 style="font-size:12px;margin:20px 0 8px">参考回滚命令</h3><div class="plan-view"><div v-for="(command, index) in plan.rollback" :key="index" class="command-line"><span>↩</span><code>mdadm {{ commandText(command) }}</code></div></div></template>
        <label v-if="plan.feasible" class="checkbox-field" style="margin-top:16px"><input v-model="confirmed" type="checkbox" /> 我确认独立备份可用，并允许执行在线迁移</label>
        <div class="form-actions"><button class="btn primary" :disabled="busy || !plan.feasible || !confirmed" @click="execute">执行在线迁移</button></div>
        <pre v-if="output" class="terminal" style="margin-top:16px">{{ output }}</pre>
      </template>
    </div></section>
  </div>
</template>
