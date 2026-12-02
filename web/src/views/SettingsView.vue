<script setup lang="ts">
import { onMounted, ref } from 'vue'
import { api } from '@/api'
import type { AuditEvent, Capabilities } from '@/api/types'
import PageHeader from '@/components/PageHeader.vue'
import StatusBadge from '@/components/StatusBadge.vue'
import { assertCommandSuccess, commandOutputText, errorMessage, formatDate } from '@/utils/format'

const capabilities = ref<Capabilities | null>(null)
const audit = ref<AuditEvent[]>([])
const argsText = ref('["--detail", "--scan"]')
const output = ref('')
const loading = ref(true)
const busy = ref(false)
const error = ref('')

async function refresh(): Promise<void> {
  loading.value = true
  try {
    const [capabilityData, auditData] = await Promise.all([api.capabilities(), api.audit()])
    capabilities.value = capabilityData
    audit.value = auditData
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    loading.value = false
  }
}

async function execute(): Promise<void> {
  error.value = ''
  let args: string[]
  try {
    const parsed = JSON.parse(argsText.value)
    if (!Array.isArray(parsed) || !parsed.every((item) => typeof item === 'string')) throw new Error('必须是字符串数组')
    args = parsed
  } catch (cause) {
    error.value = `参数 JSON 无效：${errorMessage(cause)}`
    return
  }
  busy.value = true
  try {
    const result = await api.rawExecute(args)
    assertCommandSuccess(result)
    output.value = commandOutputText(result)
  } catch (cause) {
    error.value = errorMessage(cause)
  } finally {
    busy.value = false
  }
}

onMounted(refresh)
</script>

<template>
  <PageHeader title="兼容命令与审计" subtitle="通过 Web 调用 RAIDman 原生兼容参数集，并追踪所有管理操作。">
    <template #actions><button class="btn" @click="refresh">刷新</button></template>
  </PageHeader>
  <div v-if="error" class="alert error">{{ error }}</div>
  <div class="two-column">
    <div class="stack">
      <section class="card"><header class="card-header"><div><h2>后端能力</h2><p>CLI 与 Web 共用同一执行后端</p></div></header><div class="card-body">
        <div v-if="loading" class="loading skeleton">正在读取能力…</div>
        <template v-else-if="capabilities"><dl class="detail-list"><div><dt>后端</dt><dd><StatusBadge :tone="capabilities.backend === 'system' ? 'success' : 'warning'">{{ capabilities.backend }}</StatusBadge></dd></div><div><dt>执行后端</dt><dd>{{ capabilities.execution_backend }}</dd></div><div><dt>API 版本</dt><dd>{{ capabilities.api_version }}</dd></div><div v-for="(enabled, feature) in capabilities.features" :key="feature"><dt>{{ feature }}</dt><dd>{{ enabled ? '支持' : '不支持' }}</dd></div></dl></template>
      </div></section>
      <section class="card"><header class="card-header"><div><h2>原生兼容命令</h2><p>参数按 JSON 字符串数组传递，不经过 shell</p></div></header><div class="card-body">
        <div class="notice warning">此入口具备与管理员 CLI 相同能力。命令会真实执行，请仅用于专用 API 未覆盖的受支持选项。</div>
        <div class="field" style="margin-top:16px"><label>参数数组</label><textarea v-model="argsText" style="min-height:130px" /></div>
        <div class="form-actions"><button class="btn primary" :disabled="busy" @click="execute">执行命令</button></div>
        <pre v-if="output" class="terminal" style="margin-top:16px">{{ output }}</pre>
      </div></section>
    </div>
    <section class="card"><header class="card-header"><div><h2>操作审计</h2><p>最近 200 条认证与阵列操作</p></div></header><div class="table-wrap"><table><thead><tr><th>时间</th><th>用户</th><th>操作</th><th>目标</th><th>结果</th></tr></thead><tbody><tr v-for="(event, index) in audit" :key="index"><td>{{ formatDate(event.timestamp) }}</td><td>{{ event.actor }}</td><td>{{ event.action }}</td><td class="mono">{{ event.target }}</td><td><StatusBadge :tone="event.success ? 'success' : 'danger'">{{ event.success ? '成功' : '失败' }}</StatusBadge></td></tr></tbody></table></div></section>
  </div>
</template>
