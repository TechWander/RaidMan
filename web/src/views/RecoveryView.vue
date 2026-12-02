<script setup lang="ts">
import { onMounted, reactive, ref } from 'vue'
import { api } from '@/api'
import type { RaidArray, RecoveryPlan } from '@/api/types'
import PageHeader from '@/components/PageHeader.vue'
import StatusBadge from '@/components/StatusBadge.vue'
import EmptyState from '@/components/EmptyState.vue'
import { assertCommandSuccess, commandOutputText, commandText, errorMessage } from '@/utils/format'

const arrays = ref<RaidArray[]>([])
const form = reactive({ array: '', replacement: '', verify_only: false })
const plan = ref<RecoveryPlan | null>(null)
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
  if (!form.array) return
  busy.value = true
  error.value = ''
  plan.value = null
  confirmed.value = false
  try {
    plan.value = await api.recoveryPlan({
      array: form.array,
      replacement: form.replacement || undefined,
      verify_only: form.verify_only,
    })
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    busy.value = false
  }
}

async function execute(): Promise<void> {
  if (!plan.value || !confirmed.value) return
  if (!window.confirm('恢复操作会写入阵列。请确认已备份关键数据并检查替代盘，是否继续？')) return
  busy.value = true
  error.value = ''
  try {
    const results = await api.executeRecovery({
      array: form.array,
      replacement: form.replacement || undefined,
      verify_only: form.verify_only,
    })
    results.forEach(assertCommandSuccess)
    output.value = results.map(commandOutputText).join('\n')
    success.value = '恢复/校验命令已执行，请重新诊断确认最终状态。'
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
  <PageHeader title="数据恢复" subtitle="从降级阵列读取数据、重建丢失成员，并执行一致性校验。">
    <template #actions><button class="btn" @click="loadArrays">刷新阵列</button></template>
  </PageHeader>
  <div v-if="error" class="alert error">{{ error }}</div>
  <div v-if="success" class="alert success">{{ success }}</div>
  <EmptyState v-if="!loading && !arrays.length" title="没有可恢复的阵列" message="仅活动阵列可生成恢复计划；停止的阵列请先通过 --assemble 装配。" />
  <div v-else class="two-column">
    <section class="card"><header class="card-header"><div><h2>恢复参数</h2><p>计划与执行使用相同参数重新计算</p></div></header><div class="card-body">
      <div class="form-grid">
        <div class="field full"><label>目标阵列</label><select v-model="form.array"><option v-for="array in arrays" :key="array.uuid" :value="array.name">{{ array.name }} · {{ array.level.toUpperCase() }} · {{ array.state }}</option></select></div>
        <div class="field full"><label>健康替代盘（重建时需要）</label><input v-model="form.replacement" placeholder="/dev/sdd" /></div>
        <div class="field full"><label class="checkbox-field"><input v-model="form.verify_only" type="checkbox" /> 仅执行一致性校验，不重建成员</label></div>
      </div>
      <div class="form-actions"><button class="btn primary block" :disabled="busy || !form.array" @click="createPlan">生成恢复计划</button></div>
      <div class="notice info" style="margin-top:18px">RAID1/5/6 可在降级状态下读取并重建；RAID0/linear 无冗余，成员缺失后无法由本工具恢复数据。</div>
    </div></section>

    <section class="card"><header class="card-header"><div><h2>恢复计划</h2><p>执行前逐条核对命令与风险</p></div><StatusBadge v-if="plan" :tone="plan.feasible ? 'success' : 'danger'">{{ plan.feasible ? '可执行' : '不可执行' }}</StatusBadge></header><div class="card-body">
      <EmptyState v-if="!plan" title="尚未生成计划" message="选择阵列和替代盘后生成恢复计划。" />
      <template v-else>
        <p class="page-subtitle">{{ plan.reason }}</p>
        <div v-for="warning in plan.warnings" :key="warning" class="notice warning" style="margin-top:12px">{{ warning }}</div>
        <div class="plan-view"><div v-for="(command, index) in plan.commands" :key="index" class="command-line"><span>$</span><code>mdadm {{ commandText(command) }}</code></div></div>
        <h3 style="font-size:12px;margin:20px 0 8px">恢复后验证</h3><ul style="font-size:11px;color:var(--muted);line-height:1.9;padding-left:18px"><li v-for="item in plan.verification" :key="item">{{ item }}</li></ul>
        <label v-if="plan.feasible" class="checkbox-field" style="margin-top:16px"><input v-model="confirmed" type="checkbox" /> 我确认备份可用，并允许执行上述恢复命令</label>
        <div class="form-actions"><button class="btn primary" :disabled="busy || !plan.feasible || !confirmed" @click="execute">执行恢复计划</button></div>
        <pre v-if="output" class="terminal" style="margin-top:16px">{{ output }}</pre>
      </template>
    </div></section>
  </div>
</template>
